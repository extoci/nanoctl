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
        history = {"segments": [{"backend": "software-openh264", "attempted": 60,
                                 "nonempty_frames": 45, "empty_outputs": 15, "failed": 0}],
                   "transitions": 0, "mixed": False}
        phase = {"seconds": 1.0, "configured_fps": 60, "attempted": 60,
                 "nonempty_frames": 45, "empty_outputs": 15, "failed": 0,
                 "bytes": 45000, "nonempty_fps": 45.0, "missed_deadlines": 0,
                 "complete": True, "backend_history": history}
        workload = {"verified": True, "requested": {"encoder": True},
                    "description": {"schema_version": 5, "observer": {"key_button_endpoint": "GetAsyncKeyState-high-bit", "key_button_attribution": "unattributed-os-state", "key_button_delivery_claim_eligible": False, "active_wait": "spin", "idle_wait": "blocking-channel"}},
                    "encoder_requested_backend": "software", "encoder_expected_backend": "software",
                    "encoder_backend_history": history,
                    "encoder_identity": {"scene": "tiles-pan-sprites-v1", "width": 1920,
                                         "height": 1080, "configured_fps": 60,
                                         "bitrate_kbps": 25000, "codec": "h264",
                                         "latency_mode": "responsiveness", "pixel_format": "rgba"},
                    "encoder_phases": {name: dict(phase) for name in ("keys", "clicks", "wheels")}}
        return [{"side": side, "workload": json.loads(json.dumps(workload))}
                for side in ("baseline", "candidate")]

    def test_observer_endpoint_and_polling_method_must_match(self):
        rows = self.encoder_rows()
        self.assertTrue(bench.workloads_verified(rows))
        for field in ("key_button_endpoint", "key_button_attribution", "key_button_delivery_claim_eligible", "active_wait", "idle_wait"):
            changed = json.loads(json.dumps(rows))
            changed[1]["workload"]["description"]["observer"][field] = "raw-event"
            self.assertFalse(bench.workloads_verified(changed), field)
        del rows[0]["workload"]["description"]
        self.assertFalse(bench.workloads_verified(rows))

    def test_unattributed_state_samples_cannot_verify_key_or_button_delivery(self):
        rows = self.encoder_rows()
        for row in rows:
            row.update(block=0, metrics={metric: [1.0, 2.0] for metric in bench.METRICS},
                       coverage={metric: {"attempted": 2, "succeeded": 2, "timed_out": 0}
                                 for metric in bench.METRICS})
        self.assertTrue(bench.workloads_verified(rows))
        pooled, compared = bench.compare_runs(rows)
        paired = bench.paired_block_comparison(rows)
        for metric in bench.METRICS[:4]:
            self.assertEqual(pooled["candidate"][metric]["mean_ms"], 1.5)
            self.assertEqual(compared[metric]["mean_ms"]["delta_percent"], 0.0)
            self.assertFalse(compared[metric]["verified"], metric)
            self.assertFalse(compared[metric]["mean_ms"]["eligible_for_claim"], metric)
            self.assertIn("unattributed", compared[metric]["unverified_reason"])
            self.assertNotIn(metric, paired)
        self.assertTrue(compared["pointer_udp_ms"]["verified"])
        self.assertIn("pointer_udp_ms", paired)
        # Old run metadata cannot grant attribution or crash report generation.
        rows[0]["workload"]["description"]["observer"] = None
        self.assertFalse(bench.compare_runs(rows)[1]["key_down_host_queue_ms"]["verified"])

    def test_backend_mode_and_actual_history_are_required_for_claims(self):
        for field in ("encoder_requested_backend", "encoder_backend_history"):
            rows = self.encoder_rows()
            del rows[0]["workload"][field]
            self.assertFalse(bench.workloads_verified(rows), field)
        rows = self.encoder_rows()
        rows[1]["workload"]["encoder_requested_backend"] = "production"
        self.assertFalse(bench.workloads_verified(rows))
        rows = self.encoder_rows()
        rows[1]["workload"]["encoder_phases"]["keys"]["backend_history"]["segments"][0]["backend"] = "hardware-mf"
        self.assertFalse(bench.workloads_verified(rows))
        rows = self.encoder_rows()
        for row in rows:
            row["workload"]["encoder_requested_backend"] = "production"
            row["workload"]["encoder_expected_backend"] = "production"
        # Production may legitimately select software on both sides.
        self.assertTrue(bench.workloads_verified(rows))

    def test_equal_fps_cannot_hide_backend_changes_or_different_fallback_timing(self):
        rows = self.encoder_rows()
        for phase in rows[1]["workload"]["encoder_phases"].values():
            phase["backend_history"]["segments"][0]["backend"] = "software-x264"
        rows[1]["workload"]["encoder_backend_history"]["segments"][0]["backend"] = "software-x264"
        self.assertFalse(bench.workloads_verified(rows))
        rows = self.encoder_rows()
        for row in rows:
            workload = row["workload"]
            workload.update(encoder_requested_backend="production", encoder_expected_backend="production")
            for history in [workload["encoder_backend_history"]] + [phase["backend_history"] for phase in workload["encoder_phases"].values()]:
                # Hardware fails inside encode, then software returns the frame.
                history["segments"].insert(0, {"backend": "hardware-mf", "attempted": 1,
                                               "nonempty_frames": 0, "empty_outputs": 0, "failed": 1})
                history.update(transitions=1, mixed=True)
        self.assertTrue(bench.workloads_verified(rows))
        # Same frame rate and backend sequence, but hardware does half the work
        # on one side. This is not equivalent measured encoder contention.
        segments = rows[1]["workload"]["encoder_phases"]["keys"]["backend_history"]["segments"]
        segments[0].update(attempted=31, nonempty_frames=30)
        segments[1].update(attempted=30, nonempty_frames=15)
        self.assertFalse(bench.workloads_verified(rows))

    def test_production_request_cannot_be_ignored_by_an_old_binary(self):
        data = self.data()
        scenario = data["scenarios"][bench.SCENARIO]
        scenario["wheel_phases"] = {name: {"complete": True} for name in ("keys", "clicks", "wheels")}
        with patch.dict(bench.os.environ, {"NANOCTL_INPUT_BENCH_ENCODER_BACKEND": "production"}, clear=True):
            missing = bench.workload_evidence(data)
        self.assertTrue(missing["requested"]["encoder"])
        self.assertFalse(missing["verified"])
        fixture = self.encoder_rows()[0]["workload"]
        scenario.update({key: value for key, value in fixture.items() if key.startswith("encoder_")})
        scenario["encoder_enabled"] = True
        for mode in ("production", "auto"):
            with patch.dict(bench.os.environ, {"NANOCTL_INPUT_BENCH_ENCODER_BACKEND": mode}, clear=True):
                workload = bench.workload_evidence(data)
            self.assertFalse(bench.workloads_verified([{"side": side, "workload": workload}
                                                     for side in ("baseline", "candidate")]))
            self.assertEqual(workload.get("encoder_expected_backend"), "production")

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
            "schema_version": 5,
            "observer": dict(bench.OBSERVER_IDENTITY),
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
        history = {"segments": [{"backend": "software-openh264", "attempted": 120,
                                 "nonempty_frames": 120, "empty_outputs": 0, "failed": 0}],
                   "transitions": 0, "mixed": False}
        phase["backend_history"] = history
        scenario.update(encoder_enabled=True, encoder_frames=150, encoder_bytes=150000,
                        encoder_requested_backend="software", encoder_backend_history=history,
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
            self.assertTrue(bench.compare_runs(rows)[1]["pointer_udp_ms"]["verified"])
            self.assertFalse(bench.compare_runs(rows)[1]["key_down_host_queue_ms"]["verified"])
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
