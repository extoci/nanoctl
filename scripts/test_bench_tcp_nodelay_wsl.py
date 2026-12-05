import json
import subprocess
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import bench_tcp_nodelay_wsl as bench


class FakeWsl:
    def __init__(self):
        self.qdiscs = [{"kind": "noqueue", "root": True, "handle": "0:"}]
        self.classes = []
        self.filters = []
        self.commands = []
        self.fail_add_after_change = False
        self.locked = False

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
        elif args[:3] == ["tc", "qdisc", "add"]:
            handle = args[args.index("handle") + 1]
            self.qdiscs = [{"kind": "netem", "root": True, "handle": handle}]
            if self.fail_add_after_change:
                raise subprocess.TimeoutExpired("wsl", 10)
        elif args[:3] == ["tc", "qdisc", "del"]:
            self.qdiscs = [{"kind": "noqueue", "root": True, "handle": "0:"}]
        return subprocess.CompletedProcess(args, 0, "", "")

    def mutations(self):
        return [args for args in self.commands if args[:2] == ["tc", "qdisc"]]


class NetworkPolicyTests(unittest.TestCase):
    def test_custom_qdiscs_classes_and_filters_are_never_replaced(self):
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
                    with bench.ack_delay("Ubuntu", "eth0", 100):
                        self.fail("custom policy was accepted")
            self.assertEqual(fake.mutations(), [])
            self.assertFalse(fake.locked)

    def test_owned_delay_is_removed_on_success_and_keyboard_interrupt(self):
        for interrupt in (False, True):
            fake = FakeWsl()
            with patch.object(bench, "run_wsl", side_effect=fake):
                try:
                    with bench.ack_delay("Ubuntu", "eth0", 100):
                        self.assertEqual(fake.qdiscs[0]["kind"], "netem")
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

    def test_timed_out_add_still_cleans_its_own_policy(self):
        fake = FakeWsl()
        fake.fail_add_after_change = True
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaises(subprocess.TimeoutExpired):
                with bench.ack_delay("Ubuntu", "eth0", 100):
                    self.fail("failed add was accepted")
        self.assertEqual([cmd[2] for cmd in fake.mutations()], ["add", "del"])
        self.assertFalse(fake.locked)

    def test_foreign_policy_is_not_removed_during_cleanup(self):
        fake = FakeWsl()
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "do not own"):
                with bench.ack_delay("Ubuntu", "eth0", 100):
                    fake.qdiscs[0]["handle"] = "foreign:"
        self.assertEqual(len(fake.mutations()), 1)
        self.assertFalse(fake.locked)

    def test_interface_validation_precedes_all_root_commands(self):
        with patch.object(bench, "run_wsl") as run:
            for interface in ("eth0; id", "eth0$(id)", "-help", "a/b", "eth0\nreboot"):
                with self.assertRaises(ValueError):
                    with bench.ack_delay("Ubuntu", interface, 100):
                        pass
            run.assert_not_called()
        fake = FakeWsl()
        with patch.object(bench, "run_wsl", side_effect=fake):
            with bench.ack_delay("Ubuntu", "eth0", 100):
                pass
        self.assertTrue(all(cmd[0] != "sh" for cmd in fake.commands))
        self.assertIn("eth0", fake.mutations()[0])

    def test_lock_contention_never_changes_policy_or_releases_another_lock(self):
        fake = FakeWsl()
        fake.locked = True
        with patch.object(bench, "run_wsl", side_effect=fake):
            with self.assertRaisesRegex(RuntimeError, "lock exists"):
                with bench.ack_delay("Ubuntu", "eth0", 100):
                    pass
        self.assertTrue(fake.locked)
        self.assertEqual(len(fake.commands), 1)

    def test_commands_have_both_windows_and_wsl_deadlines(self):
        with patch.object(bench.subprocess, "run") as run, patch.object(bench, "wsl_executable", return_value="wsl"):
            bench.run_wsl(["tc", "qdisc", "show"], "Ubuntu")
            self.assertEqual(run.call_args.kwargs["timeout"], 10)
            self.assertIn("timeout", run.call_args.args[0])
            self.assertEqual(run.call_args.args[0][-3:], ["tc", "qdisc", "show"])


class EndpointTests(unittest.TestCase):
    def test_endpoint_cleanup_and_launcher_reap_run_on_failure_and_interrupt(self):
        for error in (KeyboardInterrupt(), RuntimeError("readiness failed"), subprocess.TimeoutExpired("server", 5)):
            process = Mock()
            process.poll.return_value = None
            process.communicate.return_value = ("", "")
            with patch.object(bench.subprocess, "Popen", return_value=process) as popen, patch.object(bench, "read_ready", side_effect=error), patch.object(bench, "wsl_path", return_value="/mnt/c/server.py"), patch.object(bench, "checked_wsl", return_value="") as cleanup:
                with self.assertRaises(type(error)):
                    bench.run_trial(Path("server.py"), "Ubuntu", "eth0", 1234, False, 8, 25)
                process.kill.assert_called_once()
                process.communicate.assert_called_once_with(timeout=5)
                args = popen.call_args.args[0]
                self.assertIn("timeout", args)
                self.assertIn("--kill-after=2s", args)
                self.assertEqual(cleanup.call_args.args[0][:3], ["python3", "-c", bench.STOP_SOURCE])
                self.assertIn(cleanup.call_args.args[0][-1], args)

    def test_endpoint_exit_during_pidfd_acquisition_is_already_clean(self):
        pidfile, cmdline = Mock(), Mock()
        pidfile.exists.return_value = True
        pidfile.read_text.return_value = json.dumps({"pid": 1234, "token": "owned-token"})
        cmdline.exists.return_value = True
        cmdline.read_bytes.return_value = b"python3\0owned-token\0"
        with patch("pathlib.Path", side_effect=[pidfile, cmdline]), patch("sys.argv", ["stop", "/tmp/owned.pid", "owned-token"]), patch("os.pidfd_open", side_effect=ProcessLookupError), patch("signal.pidfd_send_signal") as signal:
            exec(compile(bench.STOP_SOURCE, "<stop-helper>", "exec"), {})
            signal.assert_not_called()
            pidfile.unlink.assert_called_once_with(missing_ok=True)

    def test_incomplete_delivery_is_not_reported_as_success(self):
        process = Mock(returncode=0)
        process.poll.return_value = 0
        process.communicate.return_value = ('{"times": [0]}', "")
        sock = Mock()
        with patch.object(bench.subprocess, "Popen", return_value=process), patch.object(bench, "read_ready"), patch.object(bench, "wsl_path", return_value="/mnt/c/server.py"), patch.object(bench, "wsl_host", return_value="127.0.0.1"), patch.object(bench, "socket_create", return_value=sock), patch.object(bench, "checked_wsl", return_value=""):
            with self.assertRaisesRegex(RuntimeError, "incomplete"):
                bench.run_trial(Path("server.py"), "Ubuntu", "eth0", 1234, False, 2, 1)
        sock.close.assert_called_once()


if __name__ == "__main__":
    unittest.main()
