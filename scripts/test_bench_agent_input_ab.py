import json
import subprocess
import tempfile
import unittest
from types import SimpleNamespace
from pathlib import Path
from unittest.mock import patch

import bench_agent_input_ab as bench


class InputBenchmarkTests(unittest.TestCase):
    def encoder_rows(self):
        phase = {"seconds": 1.0, "configured_fps": 60, "attempted": 60,
                 "nonempty_frames": 45, "empty_outputs": 15, "failed": 0,
                 "bytes": 45000, "nonempty_fps": 45.0, "missed_deadlines": 0,
                 "complete": True}
        workload = {"verified": True, "requested": {"encoder": True},
                    "encoder_identity": {"scene": "tiles-pan-sprites-v1", "width": 1920,
                                         "height": 1080, "configured_fps": 60,
                                         "bitrate_kbps": 25000, "codec": "h264",
                                         "latency_mode": "responsiveness", "pixel_format": "rgba"},
                    "encoder_phases": {name: dict(phase) for name in ("keys", "clicks", "wheels")}}
        return [{"side": side, "workload": json.loads(json.dumps(workload))}
                for side in ("baseline", "candidate")]

    def test_equal_fps_cannot_certify_different_or_missing_scene_and_settings(self):
        rows = self.encoder_rows()
        self.assertTrue(bench.workloads_verified(rows))
        for field, value in (("scene", "pixel-noise-v1"), ("bitrate_kbps", 8000)):
            with self.subTest(field=field):
                changed = json.loads(json.dumps(rows))
                changed[0]["workload"]["encoder_identity"][field] = value
                self.assertFalse(bench.workloads_verified(changed))
        for row in rows:
            del row["workload"]["encoder_identity"]
        self.assertFalse(bench.workloads_verified(rows))

    def test_equal_output_fps_cannot_hide_different_attempts_and_skips(self):
        rows = self.encoder_rows()
        rows[1]["workload"]["encoder_phases"]["keys"].update(attempted=45, empty_outputs=0)
        self.assertFalse(bench.workloads_verified(rows))
        rows = self.encoder_rows()
        rows[1]["workload"]["encoder_phases"]["keys"]["missed_deadlines"] = 20
        self.assertFalse(bench.workloads_verified(rows))
        rows = self.encoder_rows()
        del rows[0]["workload"]["encoder_phases"]["keys"]["empty_outputs"]
        self.assertFalse(bench.workloads_verified(rows))

    def test_benchmark_source_must_match_before_building_either_side(self):
        with tempfile.TemporaryDirectory() as temp:
            trees = [Path(temp) / side for side in ("base", "candidate")]
            for tree, source in zip(trees, (b"old scene", b"new scene")):
                path = tree / "crates/nanoctl-agent/src/input_benchmark.rs"
                path.parent.mkdir(parents=True)
                path.write_bytes(source)
            with self.assertRaisesRegex(RuntimeError, "same benchmark"):
                bench.benchmark_source_hash(*trees)
            (trees[0] / "crates/nanoctl-agent/src/input_benchmark.rs").write_bytes(b"new scene")
            self.assertEqual(len(bench.benchmark_source_hash(*trees)), 64)

    def data(self):
        data = {
            "scenarios": {bench.SCENARIO: {metric: [1.0, 2.0] for metric in bench.METRICS}},
            "summaries": {
                f"{bench.SCENARIO}.{metric.removesuffix('_ms')}": {
                    "attempted": 3, "succeeded": 2, "timed_out": 1,
                } for metric in bench.METRICS
            },
        }
        # Wheel timeouts remain capped samples, with all 32 probe attempts kept.
        data["scenarios"][bench.SCENARIO]["wheel_host_queue_ms"] = [1.0] * 31 + [100.0]
        data["summaries"][f"{bench.SCENARIO}.wheel_host_queue"] = {
            "attempted": 32, "succeeded": 31, "timed_out": 1,
        }
        return data

    def test_existing_results_are_refused_before_execution(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "old.json"
            path.write_text("{}")
            with patch.object(bench, "run") as run:
                with self.assertRaisesRegex(RuntimeError, "existing result"):
                    bench.run_benchmark(Path(temp) / "test.exe", path)
                run.assert_not_called()

    def test_zero_tests_and_missing_fresh_results_fail(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "result.json"
            for output, reason in [("test result: ok. 0 passed;", "did not run"),
                                   ("test input::windows_gaming_input_latency_benchmark ... ok\ntest result: ok. 1 passed;", "no fresh result")]:
                with patch.object(bench, "run", return_value=output):
                    with self.assertRaisesRegex(RuntimeError, reason):
                        bench.run_benchmark(Path(temp) / "test.exe", path)
                self.assertEqual(list(Path(temp).iterdir()), [])

    def test_nocapture_output_can_contain_the_report_before_ok(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "result.json"
            def invoke(*args, **kwargs):
                path.write_text(json.dumps(self.data()))
                return ("test input::windows_gaming_input_latency_benchmark ... input-latency-benchmark {}\nok\n"
                        "test result: ok. 1 passed;")
            with patch.object(bench, "run", side_effect=invoke):
                data = bench.run_benchmark(Path(temp) / "test.exe", path)
            self.assertIn("elapsed_seconds", data)
            self.assertEqual(list(Path(temp).iterdir()), [path])

    def test_coverage_preserves_timeouts_and_blocks_improvement_claims(self):
        data = self.data()
        counts = bench.coverage(data)
        rows = [{"side": side, "block": 0, "metrics": bench.extract(data), "coverage": counts,
                 "workload": {"verified": True, "requested": {"wheel": True}}}
                for side in ("baseline", "candidate")]
        _, compared = bench.compare_runs(rows)
        self.assertEqual(counts[bench.METRICS[0]]["timed_out"], 1)
        self.assertFalse(compared[bench.METRICS[0]]["verified"])
        self.assertEqual(counts["wheel_host_queue_ms"], {"attempted": 32, "succeeded": 31, "timed_out": 1})
        self.assertFalse(compared["wheel_host_queue_ms"]["verified"])
        self.assertFalse(compared["wheel_host_queue_ms"]["mean_ms"]["eligible_for_claim"])
        self.assertEqual(bench.paired_block_comparison(rows), {})
        data["summaries"][f"{bench.SCENARIO}.{bench.METRICS[0].removesuffix('_ms')}"]["succeeded"] = 1
        with self.assertRaisesRegex(ValueError, "inconsistent"):
            bench.coverage(data)

    def test_background_workload_evidence_is_retained_and_required_for_claims(self):
        data = self.data()
        scenario = data["scenarios"][bench.SCENARIO]
        scenario["wheel_phases"] = {name: {"complete": True, "attempted": 60,
                                                 "delivered": 60, "failed": 0, "applied": 59,
                                                 "seconds": 2.0, "applied_hz": 29.5}
                                    for name in ("keys", "clicks", "wheels")}
        with patch.dict(bench.os.environ, {}, clear=True):
            good = bench.workload_evidence(data)
            self.assertTrue(good["verified"])
            retained = json.loads(json.dumps(good))
            self.assertEqual(retained["wheel_phases"]["keys"]["applied"], 59)
            scenario["wheel_phases"]["clicks"].update(complete=False, applied=0)
            self.assertFalse(bench.workload_evidence(data)["verified"])
            del scenario["wheel_phases"]
            self.assertFalse(bench.workload_evidence(data)["verified"])
        self.assertFalse(bench.workloads_verified([{}]))

    def test_workload_evidence_survives_raw_cleanup_and_blocks_slow_encoder_claims(self):
        data = self.data()
        scenario = data["scenarios"][bench.SCENARIO]
        phase = {"seconds": 2.0, "attempted": 120, "nonempty_frames": 120,
                 "configured_fps": 60, "empty_outputs": 0, "failed": 0,
                 "bytes": 120000, "nonempty_fps": 60.0, "missed_deadlines": 0, "complete": True}
        scenario.update(encoder_enabled=True, encoder_frames=150, encoder_bytes=150000,
                        encoder_identity=self.encoder_rows()[0]["workload"]["encoder_identity"],
                        encoder_workload="software CPU stress, no capture or encoded delivery",
                        encoder_phases={name: dict(phase) for name in ("keys", "clicks", "wheels")},
                        wheel_phases={name: {"complete": True, "attempted": 60, "delivered": 60,
                                             "applied": 59, "seconds": 2.0, "applied_hz": 29.5}
                                      for name in ("keys", "clicks", "wheels")})
        # Use full probe coverage so only workload evidence controls claim eligibility.
        for metric in bench.METRICS:
            samples = scenario[metric]
            data["summaries"][f"{bench.SCENARIO}.{metric.removesuffix('_ms')}"] = {
                "attempted": len(samples), "succeeded": len(samples), "timed_out": 0,
            }
        with patch.dict(bench.os.environ, {}, clear=True):
            good = bench.workload_evidence(data)
            self.assertTrue(good["verified"])
            rows = [{"side": side, "block": 0, "metrics": bench.extract(data),
                     "coverage": bench.coverage(data), "workload": json.loads(json.dumps(good))}
                    for side in ("baseline", "candidate")]
            self.assertTrue(bench.compare_runs(rows)[1][bench.METRICS[0]]["verified"])
            self.assertTrue(bench.paired_block_comparison(rows))
            scenario["encoder_phases"]["clicks"].update(nonempty_frames=10, nonempty_fps=5.0,
                                                       missed_deadlines=10, complete=False)
            rows[1]["workload"] = bench.workload_evidence(data)
            with tempfile.TemporaryDirectory() as temp:
                raw = Path(temp) / "run.json"
                raw.write_text(json.dumps(data))
                aggregate = json.dumps(rows)
                raw.unlink()
            retained = json.loads(aggregate)
            bad = retained[1]["workload"]["encoder_phases"]["clicks"]
            self.assertEqual(bad["nonempty_frames"], 10)
            self.assertEqual(bad["missed_deadlines"], 10)
            self.assertFalse(bench.compare_runs(retained)[1][bench.METRICS[0]]["verified"])
            self.assertEqual(bench.paired_block_comparison(retained), {})
            del scenario["wheel_phases"]
            self.assertFalse(bench.workload_evidence(data)["verified"])
        del scenario["encoder_phases"]
        with patch.dict(bench.os.environ, {"NANOCTL_INPUT_BENCH_ENCODER": "1"}):
            self.assertFalse(bench.workload_evidence(data)["verified"])

    def test_provenance_requires_commit_sha_and_hashes_file_bytes(self):
        with patch.object(bench, "run", return_value="a" * 40 + "\n") as run:
            self.assertEqual(bench.resolve_ref(Path("."), "HEAD"), "a" * 40)
            self.assertIn("HEAD^{commit}", run.call_args.args[0])
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "binary.exe"
            path.write_bytes(b"abc")
            self.assertEqual(bench.executable_hash(path), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")

    def test_timeout_stops_process_group_and_reaps_child(self):
        with patch.object(bench.subprocess, "Popen") as popen, patch.object(bench.os, "killpg") as kill:
            child = popen.return_value
            child.communicate.side_effect = [subprocess.TimeoutExpired("git", 1), ("", None)]
            with self.assertRaises(subprocess.TimeoutExpired):
                bench.run(["git"], timeout=1)
            self.assertEqual(child.communicate.call_count, 2)
            kill.assert_called_once_with(child.pid, bench.signal.SIGTERM)

    def test_build_failure_removes_both_owned_worktrees(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            repo = root / "repo"
            repo.mkdir()
            def fail(*args):
                args[3].mkdir()
                args[4].mkdir()
                raise RuntimeError("build failed")

            def remove(command, **kwargs):
                Path(command[-1]).rmdir()
                return ""

            with patch.object(bench, "os", SimpleNamespace(name="nt")), patch.object(bench, "resolve_ref", return_value="a" * 40), patch.object(bench.tempfile, "mkdtemp", return_value=str(root / "owned")), patch.object(bench, "execute", side_effect=fail), patch.object(bench, "run", side_effect=remove) as run:
                with patch("sys.argv", ["bench", "--repo", str(repo), "--base-ref", "a", "--candidate-ref", "b"]):
                    with self.assertRaisesRegex(RuntimeError, "build failed"):
                        bench.main()
                self.assertEqual(run.call_count, 2)
                self.assertFalse((root / "owned").exists())


if __name__ == "__main__":
    unittest.main()
