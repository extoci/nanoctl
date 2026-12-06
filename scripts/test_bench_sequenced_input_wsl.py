import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import bench_sequenced_input_wsl as bench


class FakeWsl:
    def __init__(self):
        self.qdiscs = [{"kind": "noqueue", "root": True, "handle": "0:"}]
        self.classes = []
        self.filters = []
        self.commands = []
        self.locked = False
        self.fail_add_after_change = False
        self.fail_delete = False
        self.competing_root = None

    def __call__(self, args, distro):
        self.commands.append(args)
        if args[:3] == ["python3", "-c", bench.LOCK_SOURCE]:
            if args[-1] == "acquire":
                if self.locked:
                    return subprocess.CompletedProcess(args, 1, "", "lock exists")
                self.locked = True
            else:
                self.locked = False
        elif args[:2] == ["tc", "-json"]:
            data = {"qdisc": self.qdiscs, "class": self.classes, "filter": self.filters}[args[2]]
            return subprocess.CompletedProcess(args, 0, json.dumps(data), "")
        elif args[:2] == ["tc", "qdisc"] and args[2] in ("add", "replace"):
            if self.competing_root is not None:
                self.qdiscs = [self.competing_root.copy()]
                self.competing_root = None
            if args[2] == "add" and self.qdiscs[0]["kind"] != "noqueue":
                return subprocess.CompletedProcess(args, 1, "", "File exists")
            self.qdiscs = [{"kind": "netem", "root": True, "handle": args[args.index("handle") + 1]}]
            self.classes = []
            if self.fail_add_after_change:
                raise subprocess.TimeoutExpired("wsl", 30)
        elif args[:3] == ["tc", "qdisc", "del"]:
            if self.fail_delete:
                return subprocess.CompletedProcess(args, 1, "", "delete failed")
            self.qdiscs = [{"kind": "noqueue", "root": True, "handle": "0:"}]
        return subprocess.CompletedProcess(args, 0, "", "")

    def mutations(self):
        return [args for args in self.commands if args[:2] == ["tc", "qdisc"]]


class NetworkPolicyTests(unittest.TestCase):
    def test_custom_policy_is_preserved_even_without_impairment(self):
        for delay in (0, 25):
            for kind in ("qdisc", "class", "filter"):
                fake = FakeWsl()
                if kind == "qdisc":
                    fake.qdiscs = [{"kind": "fq_codel", "handle": "123:", "root": True}]
                elif kind == "class":
                    fake.classes = [{"kind": "htb"}]
                else:
                    fake.filters = [{"kind": "bpf"}]
                with patch.object(bench, "run_wsl", side_effect=fake):
                    with self.assertRaisesRegex(RuntimeError, "custom network policy"):
                        with bench.netem("Ubuntu", "eth0", delay, 0):
                            self.fail("custom policy was accepted")
                self.assertEqual(fake.mutations(), [])
                self.assertFalse(fake.locked)

    def test_foreign_root_installed_after_inspection_is_never_replaced(self):
        fake = FakeWsl()
        foreign = {"kind": "htb", "handle": "123:", "root": True}
        fake.competing_root = foreign
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaises(RuntimeError):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    self.fail("concurrent custom policy was overwritten")
        self.assertEqual(fake.qdiscs, [foreign])
        self.assertFalse(any(command[2] == "del" for command in fake.mutations()))
        self.assertFalse(fake.locked)

    def test_custom_multiqueue_child_is_never_replaced(self):
        fake = FakeWsl()
        fake.qdiscs = [
            {"kind": "mq", "handle": "0:", "root": True},
            {"kind": "pfifo_fast", "handle": "123:", "parent": ":1"},
        ]
        original = [entry.copy() for entry in fake.qdiscs]
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "custom network policy"):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    self.fail("custom child was accepted")
        self.assertEqual(fake.qdiscs, original)
        self.assertEqual(fake.mutations(), [])

    def test_report_contains_only_the_applied_loss_model(self):
        for options, percent, gemodel in [
            ([], 5.0, None),
            (["--loss-percent", "0"], 0.0, None),
            (["--loss-gemodel", "2,50,90,0"], None, ["2%", "50%", "90%", "0%"]),
        ]:
            with self.subTest(options=options), tempfile.TemporaryDirectory() as temp:
                report = Path(temp) / "report.json"
                args = ["probe", "--trials", "1", "--events", "1", "--report", str(report), *options]
                with patch("sys.argv", args), patch.object(bench, "netem") as network, patch.object(bench, "wsl_host", return_value="host"), patch.object(bench, "run_trial", return_value=[1.0]), patch("builtins.print"):
                    self.assertEqual(bench.main(), 0)
                scenario = json.loads(report.read_text())["scenario"]
                self.assertEqual(scenario["loss_percent"], percent)
                self.assertEqual(scenario["loss_gemodel"], gemodel)
                self.assertEqual(network.call_args.args[3], percent or 0.0)

    def test_owned_qdisc_is_removed_on_success_and_interrupt(self):
        for interrupt in (False, True):
            fake = FakeWsl()
            with patch.object(bench, "run_wsl", side_effect=fake):
                try:
                    with bench.netem("Ubuntu", "eth0", 25, 5):
                        if interrupt:
                            raise KeyboardInterrupt()
                except KeyboardInterrupt:
                    pass
            add, remove = fake.mutations()
            self.assertEqual(add[2], "add")
            self.assertEqual(remove[2], "del")
            self.assertEqual(add[add.index("handle") + 1], remove[-1])
            self.assertFalse(fake.locked)
            self.assertEqual(fake.qdiscs[0]["kind"], "noqueue")

    def test_zero_impairment_does_not_change_default_policy(self):
        fake = FakeWsl()
        with patch.object(bench, "run_wsl", side_effect=fake):
            with bench.netem("Ubuntu", "eth0", 0, 0):
                pass
        self.assertEqual(fake.mutations(), [])

    def test_timeout_after_add_cleans_owned_policy(self):
        fake = FakeWsl()
        fake.fail_add_after_change = True
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaises(subprocess.TimeoutExpired):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    self.fail("failed add was accepted")
        self.assertEqual([cmd[2] for cmd in fake.mutations()], ["add", "del"])
        self.assertFalse(fake.locked)

    def test_foreign_qdisc_is_not_deleted(self):
        fake = FakeWsl()
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "do not own"):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    fake.qdiscs[0]["handle"] = "foreign:"
        self.assertEqual(len(fake.mutations()), 1)
        self.assertFalse(fake.locked)

    def test_failed_cleanup_is_reported(self):
        fake = FakeWsl()
        fake.fail_delete = True
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "delete failed"):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    pass
        self.assertFalse(fake.locked)

    def test_interface_validation_precedes_root_commands(self):
        with patch.object(bench, "run_wsl") as run:
            for name in ("eth0; id", "eth0$(id)", "-help", "a/b", "eth0\nreboot"):
                with self.assertRaises(ValueError):
                    with bench.netem("Ubuntu", name, 25, 5):
                        pass
            run.assert_not_called()
        fake = FakeWsl()
        with patch.object(bench, "run_wsl", side_effect=fake):
            with bench.netem("Ubuntu", "eth0", 25, 5):
                pass
        self.assertTrue(all(cmd[0] != "sh" for cmd in fake.commands))


    def test_empty_tc_json_output_means_no_entries(self):
        def empty_classes(args, distro):
            if args[:3] == ["tc", "-json", "class"]:
                return ""
            return "[]"
        with patch.object(bench, "checked_wsl", side_effect=empty_classes):
            self.assertEqual(bench.policy("Ubuntu", "eth0")["class"], [])

    def test_competing_probe_does_not_change_policy_or_release_lock(self):
        fake = FakeWsl()
        fake.locked = True
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "lock exists"):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    pass
        self.assertTrue(fake.locked)
        self.assertEqual(len(fake.commands), 1)


    def test_existing_multiqueue_root_is_not_replaced(self):
        fake = FakeWsl()
        fake.qdiscs = [{"kind": "mq", "handle": "0:", "root": True}] + [
            {"kind": "pfifo_fast", "handle": "0:", "parent": f":{index}"} for index in range(1, 9)
        ]
        fake.classes = [{"kind": "mq", "handle": f":{index}", "root": True} for index in range(1, 9)]
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "custom network policy"):
                with bench.netem("Ubuntu", "eth0", 25, 5):
                    self.fail("existing multiqueue root was accepted")
        self.assertEqual(fake.mutations(), [])
        self.assertFalse(fake.locked)


    def test_gemodel_loss_is_encoded_without_shell_evaluation(self):
        fake = FakeWsl()
        with patch.object(bench, "run_wsl", side_effect=fake):
            with bench.netem("Ubuntu", "eth0", 25, 0, bench.parse_gemodel("2,50,90,0")):
                pass
        add, remove = fake.mutations()
        self.assertEqual(add[add.index("loss"):add.index("loss") + 6], ["loss", "gemodel", "2%", "50%", "90%", "0%"])
        self.assertTrue(all(cmd[0] != "sh" for cmd in fake.commands))

    def test_gemodel_validation(self):
        for value in ("2,50,90", "2,50,90,101", "2,50,90,x", "2;id,50,90,0"):
            with self.assertRaises(ValueError):
                bench.parse_gemodel(value)
        self.assertEqual(bench.parse_gemodel("2%,50%,90%,0%"), ["2%", "50%", "90%", "0%"])


class TimingTests(unittest.TestCase):
    def test_sender_pause_is_not_transport_queueing_but_receiver_delay_is(self):
        # A 100 ms sender pause, then catch-up at the intended 25 ms cadence.
        sent = {0: 10.0, 1: 10.125, 2: 10.125, 3: 10.125, 4: 10.125}
        applied = {seq: timestamp + 500.025 for seq, timestamp in sent.items()}
        self.assertTrue(all(abs(value) < 1e-8 for value in bench.excess_queueing(applied, sent)))
        applied[4] += 0.075
        self.assertAlmostEqual(bench.excess_queueing(applied, sent)[4], 75)

    def test_run_trial_uses_client_actual_sends(self):
        process = Mock(returncode=0)
        process.stdout.readline.return_value = "READY\n"
        process.communicate.return_value = (json.dumps({"events": {0: 500.025, 1: 500.150}}), "")
        client = subprocess.CompletedProcess([], 0, json.dumps({"sends": {0: 10.0, 1: 10.125}}), "")
        with patch.object(bench.subprocess, "Popen", return_value=process), patch.object(bench, "run_wsl", return_value=client), patch.object(bench, "wsl_path", return_value="client.py"):
            result = bench.run_trial(mode="tcp", server_script=Path("server.py"), client_script=Path("client.py"), distro="Ubuntu", host="host", port=1234, events=2, interval_ms=25)
        self.assertTrue(all(abs(value) < 1e-8 for value in result))

    def test_client_records_each_first_send_boundary(self):
        tcp = Mock()
        timestamps = iter([10, 10, 10.001, 10.125, 10.126])
        output = []
        with patch("socket.create_connection", return_value=tcp), patch("sys.argv", ["client", "tcp", "host", "1234", "2", "0.025"]), patch("time.perf_counter", side_effect=lambda: next(timestamps)), patch("time.sleep"), patch("builtins.print", side_effect=lambda value, **kw: output.append(value)):
            exec(compile(bench.CLIENT_SOURCE, "<client>", "exec"), {})
        self.assertEqual(json.loads(output[0])["sends"], {"0": 10.001, "1": 10.126})
        self.assertEqual(tcp.sendall.call_count, 2)


if __name__ == "__main__":
    unittest.main()
