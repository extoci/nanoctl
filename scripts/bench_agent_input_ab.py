#!/usr/bin/env python3
"""Repeatable A/B runner for the Windows gaming input benchmark.

Builds baseline and candidate agent test binaries in detached worktrees, copies
both binaries once, then alternates benchmark executions without further source
or target-dir mutation. Block order is randomized with balanced side counts so process-start and
machine-drift bias is not assigned to the same side every time. Reports the loaded gaming scenario plus regression
metrics for keys and pointer motion.

Example:
    python scripts/bench_agent_input_ab.py --base-ref origin/master         --candidate-ref <commit-or-branch> --blocks 4
"""

import argparse
import hashlib
import json
import math
import os
import random
import shutil
import signal
import subprocess
import sys
import time
import tempfile
import re
from pathlib import Path

SCENARIO = "gaming_video_1080p60_25mbps_motion120hz_wheel30hz"
METRICS = [
    "mouse_down_host_queue_ms",
    "mouse_up_host_queue_ms",
    "key_down_host_queue_ms",
    "key_up_host_queue_ms",
    "pointer_udp_ms",
    "isolated_relative_raw_input_udp_ms",
    "wheel_host_queue_ms",
]


def run(cmd, cwd=None, env=None, check=True, timeout=600, cancel_path=None):
    process = subprocess.Popen(
        [str(part) for part in cmd], cwd=cwd, env=env, text=True,
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
        **({"creationflags": subprocess.CREATE_NEW_PROCESS_GROUP} if os.name == "nt"
           else {"start_new_session": True}),
    )
    try:
        output, _ = process.communicate(timeout=timeout)
    except BaseException:
        # The input owner needs time to cancel the Rust future and restore the desktop.
        if cancel_path is not None:
            cancel_path.write_text("stop")
        elif os.name != "nt":
            os.killpg(process.pid, signal.SIGTERM)
        else:
            subprocess.run(["taskkill", "/pid", str(process.pid), "/t"],
                           capture_output=True, timeout=5)
        try:
            process.communicate(timeout=20 if cancel_path else 3)
        except subprocess.TimeoutExpired:
            if os.name == "nt":
                subprocess.run(["taskkill", "/pid", str(process.pid), "/t", "/f"],
                               capture_output=True, timeout=5)
            else:
                os.killpg(process.pid, signal.SIGKILL)
            process.communicate(timeout=5)
        raise
    if check and process.returncode != 0:
        raise RuntimeError(f"command failed ({process.returncode}): {cmd}\n{output}")
    return output


def resolve_ref(repo, ref):
    sha = run(["git", "rev-parse", "--verify", f"{ref}^{{commit}}"], cwd=repo, timeout=30).strip()
    if not re.fullmatch(r"[0-9a-f]{40,64}", sha):
        raise RuntimeError(f"invalid commit SHA for {ref}")
    return sha


def reset_worktree(repo, path, sha):
    # Never remove an existing path. Each invocation owns a new directory.
    run(["git", "worktree", "add", "--detach", str(path), sha], cwd=repo, timeout=30)


def executable_hash(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def benchmark_source_hash(base_tree, candidate_tree):
    source = Path("crates/nanoctl-agent/src/input_benchmark.rs")
    baseline = executable_hash(base_tree / source)
    if baseline != executable_hash(candidate_tree / source):
        raise RuntimeError("apply the same benchmark code to both refs before comparing input latency")
    return baseline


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
            "--message-format=json",
        ],
        cwd=worktree,
        env=env,
    )
    executables = []
    for line in output.splitlines():
        try:
            artifact = json.loads(line)
        except json.JSONDecodeError:
            continue
        executable = artifact.get("executable")
        if executable and Path(executable).name.startswith("nanoctl-"):
            executables.append(Path(executable))
    if not executables:
        raise RuntimeError(f"no agent test executable found in cargo artifact output\n{output}")
    binary = executables[-1]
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
    if output_json.exists():
        raise RuntimeError(f"refusing an existing result path: {output_json}")
    env = os.environ.copy()
    env["NANOCTL_INPUT_BENCH_OUT"] = str(output_json)
    started = time.monotonic()
    args = ["windows_gaming_input_latency_benchmark", "--ignored", "--nocapture", "--test-threads=1"]
    cancel_path = output_json.with_suffix(".cancel")
    config_path = output_json.with_suffix(".command.json")
    config_path.write_text(json.dumps({
        "command": str(binary), "args": args, "cwd": str(binary.parent),
        "cancelPath": str(cancel_path), "timeoutMs": timeout * 1000, "parentPid": os.getpid(),
    }))
    try:
        output = run([
            "powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
            "-File", Path(__file__).with_name("windows_input_guard.ps1"),
            "-ConfigPath", config_path,
        ], env=env, timeout=timeout + 20, cancel_path=cancel_path)
        if not re.search(r"test .*windows_gaming_input_latency_benchmark \.\.\.", output) or not re.search(r"test result: ok\. 1 passed;", output):
            raise RuntimeError(f"intended benchmark did not run exactly once\n{output}")
        if not output_json.is_file():
            raise RuntimeError("benchmark produced no fresh result")
        data = json.loads(output_json.read_text())
        data["elapsed_seconds"] = time.monotonic() - started
        return data
    finally:
        config_path.unlink(missing_ok=True)
        cancel_path.unlink(missing_ok=True)


def coverage(data):
    result = {}
    metrics = extract(data)
    for metric in METRICS:
        summary = data["summaries"][f"{SCENARIO}.{metric.removesuffix('_ms')}"]
        counts = {key: summary[key] for key in ("attempted", "succeeded", "timed_out")}
        if any(type(value) is not int or value < 0 for value in counts.values()):
            raise ValueError(f"invalid probe counts: {metric}")
        expected_samples = counts["attempted"] if metric == "wheel_host_queue_ms" else counts["succeeded"]
        if counts["attempted"] <= 0 or expected_samples != len(metrics[metric]) or counts["attempted"] != counts["succeeded"] + counts["timed_out"]:
            raise ValueError(f"inconsistent probe counts: {metric}")
        if any(not isinstance(value, (int, float)) or not math.isfinite(value) or value <= 0 for value in metrics[metric]):
            raise ValueError(f"invalid latency: {metric}")
        result[metric] = counts
    return result


def workload_evidence(data):
    """Keep workload proof in the aggregate report after owned run files are removed."""
    scenario = data["scenarios"][SCENARIO]
    required = {"wheel": True,
                "gamepad": "NANOCTL_INPUT_BENCH_GAMEPAD" in os.environ or bool(scenario.get("gamepad_phases")),
                "encoder": ("NANOCTL_INPUT_BENCH_ENCODER" in os.environ
                            or "NANOCTL_INPUT_BENCH_ENCODER_BACKEND" in os.environ
                            or scenario.get("encoder_enabled", False))}
    evidence = {key: value for key, value in scenario.items()
                if key.startswith(("gamepad_", "wheel_", "encoder_")) and not key.endswith("_ms")}
    evidence["requested"] = required
    requested_backend = os.environ.get("NANOCTL_INPUT_BENCH_ENCODER_BACKEND", "software")
    evidence["encoder_expected_backend"] = "production" if requested_backend == "auto" else requested_backend
    evidence["description"] = {key: data.get(key) for key in ("schema_version", "workload", "video", "observer")}
    evidence["verified"] = all(
        not enabled or ({"keys", "clicks", "wheels"}.issubset(evidence.get(f"{kind}_phases", {}))
                        and all(phase.get("complete") is True for phase in evidence[f"{kind}_phases"].values()))
        for kind, enabled in required.items()
    )
    return evidence


def workload_rates_match(rows, tolerance=0.05):
    """Require equivalent sustained load rates on both sides.

    Phase completion alone proves each side did meaningful work, but a broad
    throughput floor can still hide a candidate that indirectly ran against a
    lighter encoder/wheel/gamepad workload. Compare the measured rates within
    a small noise tolerance before accepting latency deltas as workload-proof.
    """
    rate_fields = {
        "wheel_phases": "applied_hz",
        "gamepad_phases": "applied_hz",
    }
    rates = {"baseline": {}, "candidate": {}}
    for row in rows:
        side = row.get("side")
        if side not in rates:
            continue
        workload = row.get("workload", {})
        for phase_key, rate_key in rate_fields.items():
            for phase, data in workload.get(phase_key, {}).items():
                rate = data.get(rate_key)
                if isinstance(rate, (int, float)) and math.isfinite(rate) and rate > 0:
                    rates[side].setdefault((phase_key, phase), []).append(rate)
    keys = set(rates["baseline"]) | set(rates["candidate"])
    for key in keys:
        baseline = rates["baseline"].get(key)
        candidate = rates["candidate"].get(key)
        if not baseline or not candidate:
            return False
        baseline_mean = sum(baseline) / len(baseline)
        candidate_mean = sum(candidate) / len(candidate)
        if abs(candidate_mean / baseline_mean - 1.0) > tolerance:
            return False
    return True


def encoder_workloads_match(rows, tolerance=0.05):
    """Equal output fps alone does not prove equal encode work or frame skipping."""
    if not any(row.get("workload", {}).get("requested", {}).get("encoder") for row in rows):
        return True
    identities = []
    values = {"baseline": {}, "candidate": {}}
    for row in rows:
        workload = row.get("workload", {})
        identity = workload.get("encoder_identity")
        if (not isinstance(identity, dict)
                or any(type(identity.get(key)) is not int or identity[key] <= 0
                       for key in ("width", "height", "configured_fps", "bitrate_kbps"))
                or any(not isinstance(identity.get(key), str) or not identity[key]
                       for key in ("scene", "codec", "latency_mode", "pixel_format"))):
            return False
        identities.append(identity)
        phases = workload.get("encoder_phases", {})
        if set(phases) != {"keys", "clicks", "wheels"} or row.get("side") not in values:
            return False
        for name, phase in phases.items():
            seconds = phase.get("seconds")
            counters = {key: phase.get(key) for key in
                        ("attempted", "nonempty_frames", "empty_outputs", "failed", "bytes", "missed_deadlines")}
            if (not isinstance(seconds, (int, float)) or not math.isfinite(seconds) or seconds <= 0
                    or any(type(value) is not int or value < 0 for value in counters.values())
                    or phase.get("configured_fps") != identity["configured_fps"]
                    or phase.get("complete") is not True):
                return False
            attempts = counters["attempted"]
            completed = sum(counters[key] for key in ("nonempty_frames", "empty_outputs", "failed"))
            # One encode can be in flight when the measured phase ends.
            if (attempts <= 0 or not 0 <= attempts - completed <= 1
                    or counters["bytes"] < counters["nonempty_frames"]
                    or counters["failed"] != 0 or counters["missed_deadlines"] > completed):
                return False
            output_fps = counters["nonempty_frames"] / seconds
            reported_fps = phase.get("nonempty_fps")
            if (not isinstance(reported_fps, (int, float)) or not math.isfinite(reported_fps)
                    or not math.isclose(output_fps, reported_fps, rel_tol=0.001)
                    or output_fps < identity["configured_fps"] * 0.75):
                return False
            measured = {key: counters[key] / seconds for key in ("attempted", "nonempty_frames", "bytes")}
            measured.update({key: counters[key] / attempts for key in ("empty_outputs", "missed_deadlines")})
            for key, value in measured.items():
                values[row["side"]].setdefault((name, key), []).append(value)
    if any(identity != identities[0] for identity in identities):
        return False
    for key in set(values["baseline"]) | set(values["candidate"]):
        sides = [values[side].get(key) for side in ("baseline", "candidate")]
        if not all(sides):
            return False
        baseline, candidate = [sum(side) / len(side) for side in sides]
        # Skip/deadline fractions use percentage points so one boundary frame
        # does not make a zero-versus-one comparison automatically incompatible.
        scale = 1.0 if key[1] in ("empty_outputs", "missed_deadlines") else baseline
        if abs(candidate - baseline) > tolerance * scale:
            return False
    return True


def encoder_provenance_match(rows, tolerance=0.05):
    if not any(row.get("workload", {}).get("requested", {}).get("encoder") for row in rows):
        return True

    def profile(history, phase=None):
        if not isinstance(history, dict):
            return None
        segments = history.get("segments")
        if (not isinstance(segments, list) or not segments
                or history.get("transitions") != len(segments) - 1
                or history.get("mixed") is not (len(segments) > 1)):
            return None
        counts = []
        backends = []
        for segment in segments:
            backend = segment.get("backend")
            fields = [segment.get(key) for key in ("attempted", "nonempty_frames", "empty_outputs", "failed")]
            if (not isinstance(backend, str) or not backend or backend in ("mixed", "uninitialized", "disabled")
                    or any(type(value) is not int or value < 0 for value in fields)
                    or fields[0] <= 0 or fields[0] != sum(fields[1:])
                    or (backends and backend == backends[-1])):
                return None
            backends.append(backend)
            counts.append(fields)
        if phase is not None:
            if (sum(count[1] for count in counts) != phase.get("nonempty_frames")
                    or sum(count[2] for count in counts) != phase.get("empty_outputs")
                    or sum(count[3] for count in counts) < phase.get("failed", 0)):
                return None
        attempts = sum(count[0] for count in counts)
        return backends, [value / attempts for count in counts for value in count]

    modes = set()
    histories = {"baseline": {}, "candidate": {}}
    for row in rows:
        workload = row.get("workload", {})
        mode = workload.get("encoder_requested_backend")
        if mode not in ("software", "production") or mode != workload.get("encoder_expected_backend"):
            return False
        modes.add(mode)
        global_profile = profile(workload.get("encoder_backend_history"))
        if global_profile is None:
            return False
        if mode == "software" and any(not backend.startswith("software-") for backend in global_profile[0]):
            return False
        histories[row["side"]].setdefault("all", []).append(global_profile)
        for name, phase in workload.get("encoder_phases", {}).items():
            phase_profile = profile(phase.get("backend_history"), phase)
            if phase_profile is None:
                return False
            if any(backend not in global_profile[0] for backend in phase_profile[0]):
                return False
            histories[row["side"]].setdefault(name, []).append(phase_profile)
    if len(modes) != 1:
        return False
    for name in set(histories["baseline"]) | set(histories["candidate"]):
        sides = [histories[side].get(name) for side in ("baseline", "candidate")]
        if not all(sides):
            return False
        profiles = sides[0] + sides[1]
        if any(item[0] != profiles[0][0] for item in profiles):
            return False
        # Whole-run history includes startup and teardown. Compare its backend
        # sequence; compare the amount of work only inside measured phases.
        if name != "all":
            means = [[sum(item[1][index] for item in side) / len(side)
                      for index in range(len(profiles[0][1]))] for side in sides]
            if any(abs(a - b) > tolerance for a, b in zip(*means)):
                return False
    return True


OBSERVER_IDENTITY = {
    "key_button_endpoint": "GetAsyncKeyState-high-bit",
    "key_button_attribution": "unattributed-os-state",
    "key_button_delivery_claim_eligible": False,
    "active_wait": "spin",
    "idle_wait": "blocking-channel",
}


def observer_methods_match(rows):
    return all(row.get("workload", {}).get("description", {}).get("schema_version") == 5
               and row["workload"]["description"].get("observer") == OBSERVER_IDENTITY
               for row in rows)


KEY_BUTTON_METRICS = {
    "key_down_host_queue_ms", "key_up_host_queue_ms",
    "mouse_down_host_queue_ms", "mouse_up_host_queue_ms",
}


def metric_attribution_verified(rows, metric):
    if metric not in KEY_BUTTON_METRICS:
        return True
    # A matching OS state can come from physical, delayed, or other injected
    # input. Matching observer methods and full coverage do not attribute it.
    observers = [(row.get("workload", {}).get("description", {}).get("observer") or {}) for row in rows]
    return bool(observers) and all(
        isinstance(observer, dict) and observer.get("key_button_delivery_claim_eligible") is True
        and observer.get("key_button_attribution") == "current-probe-correlated"
        for observer in observers
    )


def workloads_verified(rows):
    # Old binaries without phase evidence cannot certify an equivalent load.
    return (bool(rows) and {row.get("side") for row in rows} == {"baseline", "candidate"}
            and all(row.get("workload", {}).get("verified") is True for row in rows)
            and len({json.dumps(row["workload"]["requested"], sort_keys=True) for row in rows}) == 1
            and observer_methods_match(rows)
            and workload_rates_match(rows)
            and encoder_workloads_match(rows)
            and encoder_provenance_match(rows))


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
            block_rows = [row for row in runs if row["block"] == block]
            complete = (workloads_verified(block_rows) and metric_attribution_verified(block_rows, metric)
                        and all(row["coverage"][metric]["timed_out"] == 0 for row in block_rows))
            attempts = [sum(row["coverage"][metric]["attempted"] for row in block_rows if row["side"] == side) for side in ("baseline", "candidate")]
            if complete and attempts[0] == attempts[1] and means.get("baseline") and "candidate" in means:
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
        counts = {}
        for side in ("baseline", "candidate"):
            counts[side] = {key: sum(row["coverage"][metric][key] for row in runs if row["side"] == side)
                            for key in ("attempted", "succeeded", "timed_out")}
        complete = (workloads_verified(runs) and metric_attribution_verified(runs, metric)
                    and counts["baseline"]["attempted"] == counts["candidate"]["attempted"]
                    and counts["baseline"]["attempted"] > 0
                    and all(row["timed_out"] == 0 for row in counts.values()))
        comparison[metric] = {"coverage": counts, "verified": complete}
        if not metric_attribution_verified(runs, metric):
            comparison[metric]["unverified_reason"] = "unattributed OS state; physical, delayed, or other injected input is not excluded"
        for key in ("mean_ms", "p50_ms", "p95_ms", "max_ms"):
            base = pooled["baseline"][metric][key]
            candidate = pooled["candidate"][metric][key]
            comparison[metric][key] = {
                "delta_ms": candidate - base,
                "delta_percent": (candidate / base - 1.0) * 100.0 if base else math.nan,
                "eligible_for_claim": complete,
            }
    return pooled, comparison


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--repo", default=Path(__file__).resolve().parents[1])
    parser.add_argument("--base-ref", required=True)
    parser.add_argument("--candidate-ref", required=True)
    parser.add_argument("--blocks", type=int, default=4, help="paired base/candidate blocks with randomized order")
    parser.add_argument("--report", default=None)
    parser.add_argument("--seed", type=int, default=None, help="random block-order seed")
    args = parser.parse_args()

    repo = Path(args.repo).resolve()
    if os.name != "nt":
        raise RuntimeError("the input benchmark requires an interactive Windows host")
    if args.blocks <= 0:
        raise ValueError("blocks must be positive")
    base_sha = resolve_ref(repo, args.base_ref)
    candidate_sha = resolve_ref(repo, args.candidate_ref)
    report_path = Path(args.report).resolve() if args.report else repo / f"input-ab-{time.time_ns()}.json"
    root = Path(tempfile.mkdtemp(prefix="nanoctl-input-ab-"))
    base_tree = root / "base-src"
    candidate_tree = root / "candidate-src"
    shared_target = root / "cargo-target"
    bin_dir = root / "bin"
    results_dir = root / "results"
    for directory in (shared_target, bin_dir, results_dir):
        directory.mkdir(parents=True, exist_ok=True)
    try:
        execute(args, repo, root, base_tree, candidate_tree, shared_target, bin_dir, results_dir,
                base_sha, candidate_sha, report_path)
    finally:
        errors = []
        for tree in (base_tree, candidate_tree):
            if tree.exists():
                try:
                    run(["git", "worktree", "remove", "--force", tree], cwd=repo, timeout=30)
                except Exception as error:
                    errors.append(str(error))
        if not errors:
            shutil.rmtree(root)
        else:
            raise RuntimeError(f"cleanup failed; retained {root}: {'; '.join(errors)}")


def execute(args, repo, root, base_tree, candidate_tree, shared_target, bin_dir, results_dir,
            base_sha, candidate_sha, report_path):
    print(f"preparing baseline={args.base_ref}")
    reset_worktree(repo, base_tree, base_sha)
    print(f"preparing candidate={args.candidate_ref}")
    reset_worktree(repo, candidate_tree, candidate_sha)
    benchmark_hash = benchmark_source_hash(base_tree, candidate_tree)

    print("building baseline and candidate once; later runs execute copied binaries")
    base_exe = bin_dir / "baseline.exe"
    candidate_exe = bin_dir / "candidate.exe"
    print(f"baseline binary: {build_binary(base_tree, shared_target, base_exe)}")
    print(f"candidate binary: {build_binary(candidate_tree, shared_target, candidate_exe)}")

    seed = args.seed if args.seed is not None else time.time_ns()
    rng = random.Random(seed)
    print(f"random block-order seed: {seed}")
    print("warming up both binaries once; warmup results are discarded")
    run_benchmark(base_exe, results_dir / "warmup-baseline.json")
    run_benchmark(candidate_exe, results_dir / "warmup-candidate.json")

    sequence = []
    for block in range(args.blocks):
        rows = [
            ("baseline", base_exe, block, 0),
            ("baseline", base_exe, block, 1),
            ("candidate", candidate_exe, block, 0),
            ("candidate", candidate_exe, block, 1),
        ]
        rng.shuffle(rows)
        sequence.extend(rows)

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
            "coverage": coverage(data),
            "workload": workload_evidence(data),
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
    report = {
        "schema_version": 2,
        "claim_scope": "Input latency under the recorded workloads. Encoder completion requires at least 75% of the target output rate, at least 45 fps for a 60 fps target. It does not prove sustained 60 fps, capture, or delivery of encoded output. Key/button values observe OS state and cannot prove delivery of the current injection. Their improvement claims remain unverified.",
        "benchmark_source_sha256": benchmark_hash,
        "workloads_verified": workloads_verified(runs),
        "base_ref": args.base_ref,
        "base_commit": base_sha,
        "candidate_commit": candidate_sha,
        "executable_sha256": {"baseline": executable_hash(base_exe), "candidate": executable_hash(candidate_exe)},
        "candidate_ref": args.candidate_ref,
        "scenario": SCENARIO,
        "sequence": "seeded randomized balanced baseline/candidate blocks",
        "seed": seed,
        "pooled": pooled,
        "candidate_minus_baseline": comparison,
        "paired_block_mean_delta_percent": paired_blocks,
        "runs": runs,
    }
    report_path.write_text(json.dumps(report, indent=2))
    if not report["workloads_verified"]:
        print("Workload coverage is incomplete or missing. All latency comparisons are unverified.")
    print("Key/button samples are unattributed OS state. Their delivery and improvement claims are unverified.")
    print("pooled candidate-minus-baseline percentages:")
    for metric in METRICS:
        row = comparison[metric]
        paired = paired_blocks.get(metric, {})
        print(
            f"{metric}: claim-eligible={row['verified']} mean={row['mean_ms']['delta_percent']:+.1f}% "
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
