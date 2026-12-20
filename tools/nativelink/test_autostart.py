"""Fast startup protocol tests; no service or subprocess is actually started."""

import concurrent.futures
import io
import json
from pathlib import Path
import subprocess
import tempfile
import sys
import threading
import unittest
from unittest import mock

import autostart
import tls


class LogTests(unittest.TestCase):
    def test_live_log_keeps_recent_output_across_compactions(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "autostart.log"
            with autostart.bounded_log(path) as pipe:
                inode = path.stat().st_ino
                for _ in range(4):
                    pipe.write(b"x" * autostart.LOG_LIMIT)
                    pipe.flush()
                    self.assertLessEqual(path.stat().st_size, autostart.LOG_LIMIT)
                    self.assertEqual(path.stat().st_ino, inode)
                pipe.write(b"recent failure")
            self.assertTrue(path.read_bytes().endswith(b"recent failure"))
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertEqual(list(path.parent.iterdir()), [path])


class StartupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.state = self.root / "state"
        self.state.mkdir(mode=0o700)
        self.workspace = self.root / "checkout"
        self.output = self.root / "output"
        self.bazelisk = self.root / "bazelisk"
        for name in ("external/+http_archive+nativelink/nativelink", "external/+webrtc+webrtc_host/host-bin",
                     "external/+os_inputs+host_runtime/runtime-root"):
            path = self.output / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("fake")
        self.patches = mock.patch.multiple(
            autostart, identity=mock.DEFAULT, alive=mock.DEFAULT,
            server_locked=mock.DEFAULT, ports_free=mock.DEFAULT,
            process_start=mock.DEFAULT, boot_id=mock.DEFAULT, wait_ready=mock.DEFAULT,
            session_info=mock.DEFAULT,
        )
        self.fakes = self.patches.start()
        self.addCleanup(self.patches.stop)
        self.fakes["identity"].return_value = "compatible"
        self.fakes["alive"].return_value = True
        self.fakes["server_locked"].return_value = False
        self.fakes["process_start"].return_value = "123"
        self.fakes["boot_id"].return_value = "boot"
        self.tls_dir = self.state / "tls/gen-aaaaaaaa"
        self.session = ("/nix/store/pinned-tools/bin", "/nix/store/pinned-pulsebeam-worker-runtime", 36, self.tls_dir)
        self.fakes["session_info"].return_value = self.session
        self.prepare_tls = mock.patch.object(tls, "prepare", return_value=self.tls_dir).start()
        self.read_tls = mock.patch.object(tls, "read_current", return_value=self.tls_dir).start()
        self.run = mock.patch.object(autostart.subprocess, "run").start()
        self.addCleanup(mock.patch.stopall)
        self.popen = mock.patch.object(autostart, "Popen").start()
        self.popen.return_value.pid = 42

    def start(self):
        return autostart.start(self.workspace, self.bazelisk, self.output, self.state)

    def marker(self, identity="compatible"):
        return {"pid": 42, "start": "123", "boot": "boot", "identity": identity, "tls_generation": self.tls_dir.name}

    def test_bootstrap_inherits_disk_target(self):
        flag = "--experimental_disk_cache_gc_max_size=1234"
        with mock.patch.dict(autostart.os.environ, PULSEBEAM_BOOTSTRAP_LIMIT=flag):
            self.start()
        self.assertIn(flag, self.run.call_args.args[0])

    def test_first_start_and_reuse(self):
        self.run.side_effect = lambda *args, stdout, **kwargs: stdout.write(b"bootstrap output\n")
        self.assertEqual(self.start(), self.session)
        self.run.assert_called_once()
        args, kwargs = self.run.call_args
        self.assertEqual(args[0], [str(self.bazelisk), f"--output_base={self.output}", "build", "--config=local", "//tools/nativelink:server"])
        self.assertEqual(kwargs["cwd"], self.workspace)
        self.assertTrue(kwargs["check"])
        self.assertEqual((self.state / "autostart.log").read_text(), "bootstrap output\n")
        self.assertEqual(kwargs["stderr"], autostart.subprocess.STDOUT)
        args, kwargs = self.popen.call_args
        self.assertEqual(args[0][1:], [str(self.workspace / "tools/nativelink/server.py"),
                         "--binary", str(self.output / "external/+http_archive+nativelink/nativelink"),
                         "--host-bin-file", str(self.output / "external/+webrtc+webrtc_host/host-bin"),
                         "--runtime-root-file", str(self.output / "external/+os_inputs+host_runtime/runtime-root"),
                         "--state", str(self.state), "--tls-dir", str(self.tls_dir)])
        self.assertTrue(kwargs["start_new_session"])
        self.assertEqual(autostart.read_marker(self.state), self.marker())
        self.assertEqual(self.start(), self.session)
        self.prepare_tls.assert_called_once_with(self.state / "tls")
        self.read_tls.assert_called_once_with(self.state / "tls")
        self.run.assert_called_once()
        self.popen.assert_called_once()
        self.assertEqual(self.fakes["wait_ready"].call_count, 2)

    def test_live_service_does_not_rotate_or_adopt_another_tls_generation(self):
        autostart.write_marker(self.state, self.marker())
        self.read_tls.return_value = self.tls_dir.with_name("gen-bbbbbbbb")
        with self.assertRaisesRegex(autostart.StartupError, "TLS generation does not match.*stop it"):
            self.start()
        self.prepare_tls.assert_not_called()
        self.popen.assert_not_called()
        self.fakes["wait_ready"].assert_not_called()

    def test_stale_and_corrupt_markers_recover(self):
        autostart.write_marker(self.state, self.marker("old"))
        self.fakes["alive"].return_value = False
        self.start()
        self.assertEqual(autostart.read_marker(self.state), self.marker())
        (self.state / "autostart.json").write_text("{broken")
        self.start()
        self.assertEqual(self.run.call_count, 2)

    def test_incompatible_live_service_is_never_killed(self):
        autostart.write_marker(self.state, self.marker("different"))
        with self.assertRaisesRegex(autostart.StartupError, "Incompatible.*stop"):
            self.start()
        self.run.assert_not_called()
        self.popen.assert_not_called()

    def test_unknown_server_or_occupied_port_fails(self):
        self.fakes["server_locked"].return_value = True
        with self.assertRaisesRegex(autostart.StartupError, "unrecognized"):
            self.start()
        self.fakes["server_locked"].return_value = False
        self.fakes["ports_free"].side_effect = autostart.StartupError("Port occupied")
        with self.assertRaisesRegex(autostart.StartupError, "Port occupied"):
            self.start()
        self.run.assert_not_called()

    def test_concurrent_starts_serialize_through_readiness(self):
        entered = threading.Event()
        release = threading.Event()

        def wait(*args):
            entered.set()
            if not release.wait(2):
                raise AssertionError("test did not release readiness")

        self.fakes["wait_ready"].side_effect = wait
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(self.start)
            self.assertTrue(entered.wait(2))
            second = pool.submit(self.start)
            # Neither the next client nor a published marker can race readiness.
            try:
                self.assertIsNone(autostart.read_marker(self.state))
                with self.assertRaises(concurrent.futures.TimeoutError):
                    second.result(timeout=0.05)
                self.run.assert_called_once()
            finally:
                release.set()
            first.result(timeout=2)
            second.result(timeout=2)
        self.run.assert_called_once()
        self.popen.assert_called_once()

    def test_symlink_lock_is_rejected(self):
        (self.state / "autostart.lock").symlink_to(self.root / "other")
        with self.assertRaises(OSError):
            self.start()
        self.run.assert_not_called()

    def test_failed_startup_cleans_up_its_child(self):
        self.fakes["wait_ready"].side_effect = autostart.StartupError("not ready")
        with self.assertRaisesRegex(autostart.StartupError, "not ready"):
            self.start()
        self.popen.return_value.terminate.assert_called_once()
        self.popen.return_value.wait.assert_called_once()
        self.assertIsNone(autostart.read_marker(self.state))

    def test_inputs_changing_during_build_fail(self):
        self.fakes["identity"].side_effect = ["before", "after"]
        with self.assertRaisesRegex(autostart.StartupError, "inputs changed"):
            self.start()
        self.popen.assert_not_called()


class CredentialStateTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name)
        self.root = self.home / "tls"
        self.root.mkdir(mode=0o700)

    def test_bootstrap_openssl_versions(self):
        for version, accepted in (
            ("OpenSSL 3.6.0 1 Oct 2025", True),
            ("OpenSSL 4.0.3 1 Sep 2026 (Library: OpenSSL 4.0.3 1 Sep 2026)", True),
            ("OpenSSL 4.1.0-dev", True),
            ("OpenSSL 1.1.1w 11 Sep 2023", False),
            ("OpenSSL 5.0.0", False),
            ("OpenSSL 34.0.0", False),
            ("OpenSSL 4.x", False),
            ("OpenSSL 4.0.3junk", False),
            ("LibreSSL 4.0.0", False),
            ("wrapper: OpenSSL 4.0.3", False),
            ("", False),
            (None, False),
        ):
            with self.subTest(version=version), \
                 mock.patch.object(tls.shutil, "which", return_value="/fake/openssl" if version is not None else None), \
                 mock.patch.object(tls.subprocess, "run", return_value=subprocess.CompletedProcess(
                     ["openssl", "version"], 0, stdout=version, stderr=""
                 )) as run:
                if accepted:
                    tls.require_openssl()
                else:
                    with self.assertRaisesRegex(tls.TLSError, "OpenSSL 3 or 4"):
                        tls.require_openssl()
                if version is None:
                    run.assert_not_called()
                else:
                    self.assertEqual(run.call_args.args[0], ["openssl", "version"])

    def fake_generation(self, name):
        path = self.root / name
        path.mkdir(mode=0o700)
        for file in tls.FILES:
            tls.atomic_write_private(path / file, "test")
        return path

    def test_v2_does_not_adopt_v1(self):
        old = self.home / ".cache/pulsebeam/nativelink/v1"
        old.mkdir(mode=0o700, parents=True)
        with mock.patch.object(Path, "home", return_value=self.home):
            self.assertEqual(autostart.state_directory(), old.with_name("v2"))
        self.assertEqual(list(old.iterdir()), [])

    def test_read_current_ignores_unpublished_generation_and_rejects_unsafe_paths(self):
        directory = self.fake_generation("gen-aaaaaaaa")
        pointer = self.root / "current"
        self.assertIsNone(tls.read_current(self.root))
        tls.atomic_write_private(pointer, "../gen-aaaaaaaa\n")
        with self.assertRaisesRegex(tls.TLSError, "Invalid TLS generation pointer"):
            tls.read_current(self.root)
        pointer.unlink()
        pointer.symlink_to(directory / tls.CA)
        with self.assertRaises(OSError):
            tls.read_current(self.root)
        tls.atomic_write_private(pointer, directory.name + "\n")
        self.assertEqual(tls.read_current(self.root), directory)
        key = directory / tls.CLIENT_KEY
        key.chmod(0o644)
        with self.assertRaisesRegex(tls.TLSError, "Unsafe file"):
            tls.read_current(self.root)
        key.unlink()
        key.symlink_to(directory / tls.SERVER_KEY)
        with self.assertRaises(OSError):
            tls.read_current(self.root)
        link = self.root / "gen-bbbbbbbb"
        link.symlink_to(directory, target_is_directory=True)
        tls.atomic_write_private(pointer, link.name + "\n")
        with self.assertRaisesRegex(tls.TLSError, "Unsafe directory"):
            tls.read_current(self.root)

    def test_stopped_service_renews_without_overwriting_generation(self):
        old = self.fake_generation("gen-aaaaaaaa")
        new = self.fake_generation("gen-bbbbbbbb")
        tls.atomic_write_private(self.root / "current", old.name + "\n")
        with mock.patch.multiple(tls, require_openssl=mock.DEFAULT, validate_certificates=mock.DEFAULT,
                                 openssl=mock.DEFAULT, generate=mock.DEFAULT) as f:
            f["openssl"].return_value.returncode = 0
            self.assertEqual(tls.prepare(self.root), old)
            f["generate"].assert_not_called()
            self.assertEqual(f["openssl"].call_args.args[:3], ("x509", "-checkend", str(30 * 86400)))
            f["generate"].return_value = new
            for failing_command in ("verify", "x509"):
                with self.subTest(failing_command=failing_command):
                    tls.atomic_write_private(self.root / "current", old.name + "\n")
                    f["openssl"].side_effect = lambda *args, **kwargs: subprocess.CompletedProcess(
                        args, int(args[0] == failing_command)
                    )
                    self.assertEqual(tls.prepare(self.root), new)
                    self.assertEqual(tls.read_current(self.root), new)
                    self.assertEqual((old / tls.CLIENT_KEY).read_text(), "test")


class ProbeTests(unittest.TestCase):
    def test_cli_reports_tools_from_the_ready_worker(self):
        with tempfile.TemporaryDirectory() as directory:
            state = Path(directory)
            config = {"workers": [{"local": {"platform_properties": {
                "pulsebeam-host-tools": {"values": ["/nix/store/pinned-tools/bin"]},
                "pulsebeam-runtime": {"values": ["/nix/store/pinned-pulsebeam-worker-runtime"]},
                "cpu_count": {"values": ["18"]},
            }}}]}
            tls.atomic_write_private(state / "config.json", json.dumps(config))
            tls_dir = state / "tls/gen-aaaaaaaa"
            session = autostart.session_info(state, tls_dir)
            self.assertEqual(session, ("/nix/store/pinned-tools/bin", "/nix/store/pinned-pulsebeam-worker-runtime", 36, tls_dir))
            with mock.patch.object(autostart, "state_directory", return_value=state), \
                 mock.patch.object(autostart, "start", return_value=session) as start, \
                 mock.patch.object(sys, "argv", ["autostart", "--workspace", "/repo", "--bazelisk", "/bazelisk", "--output-base", "/output", "--print-session"]), \
                 mock.patch.object(sys, "stdout", new_callable=io.StringIO) as output:
                self.assertEqual(autostart.main(), 0)
                self.assertEqual(output.getvalue(), f"/nix/store/pinned-tools/bin\n/nix/store/pinned-pulsebeam-worker-runtime\n36\n{tls_dir}\n")
                start.assert_called_once()

    def test_readiness_requires_both_owned_listeners_and_lock(self):
        with mock.patch.multiple(autostart, alive=mock.DEFAULT, server_locked=mock.DEFAULT,
                                 owns_lock=mock.DEFAULT, listening_ports=mock.DEFAULT,
                                 time=mock.DEFAULT) as f, \
             mock.patch.multiple(tls, client_context=mock.DEFAULT, server_certificate=mock.DEFAULT, verify_http2=mock.DEFAULT) as t:
            f["alive"].return_value = True
            f["server_locked"].return_value = True
            f["owns_lock"].return_value = True
            f["listening_ports"].side_effect = [{50051}, {50051, 50061}, {50051, 50061}]
            f["time"].monotonic.return_value = 0
            autostart.wait_ready(Path("/state"), {"pid": 7}, Path("/tls"))
            self.assertEqual(f["time"].sleep.call_count, 1)
            self.assertEqual([call.args[0] for call in t["verify_http2"].call_args_list], list(autostart.PORTS))
            f["listening_ports"].side_effect = None
            f["listening_ports"].return_value = set(autostart.PORTS)
            t["verify_http2"].side_effect = [None, tls.TLSError("rejected")]
            with self.assertRaisesRegex(autostart.StartupError, "readiness failed.*50061.*rejected"):
                autostart.wait_ready(Path("/state"), {"pid": 7}, Path("/tls"))

    def test_listener_probe_only_counts_process_socket_inodes(self):
        fd = mock.Mock()
        fd_dir = mock.Mock()
        fd_dir.iterdir.return_value = [fd]
        tcp = mock.Mock()
        tcp.read_text.return_value = ("header\n"
            "0: 0100007F:C387 00000000:0000 0A 0:0 0:0 0 1000 0 111\n"
            "1: 0100007F:C38F 00000000:0000 0A 0:0 0:0 0 1000 0 222\n")
        with mock.patch.object(autostart, "Path", side_effect=[fd_dir, tcp]), \
             mock.patch.object(autostart.os, "readlink", return_value="socket:[111]"):
            self.assertEqual(autostart.listening_ports(7), {50055})

    def test_readiness_times_out_for_unowned_listeners(self):
        with mock.patch.multiple(autostart, alive=mock.DEFAULT, server_locked=mock.DEFAULT,
                                 owns_lock=mock.DEFAULT, listening_ports=mock.DEFAULT,
                                 time=mock.DEFAULT) as f, \
             mock.patch.multiple(tls, client_context=mock.DEFAULT, server_certificate=mock.DEFAULT, verify_http2=mock.DEFAULT) as t:
            f["alive"].return_value = True
            f["server_locked"].return_value = True
            f["owns_lock"].return_value = False
            f["listening_ports"].return_value = {50051, 50061}
            f["time"].monotonic.side_effect = [0, 1, 31]
            with self.assertRaisesRegex(autostart.StartupError, "did not become ready"):
                autostart.wait_ready(Path("/state"), {"pid": 7}, Path("/tls"))
            f["listening_ports"].assert_not_called()
            t["verify_http2"].assert_not_called()

    def test_occupied_port_is_not_treated_as_service(self):
        sock = mock.Mock()
        sock.bind.side_effect = OSError("in use")
        with mock.patch.object(autostart.socket, "socket", return_value=sock):
            with self.assertRaisesRegex(autostart.StartupError, "50051.*occupied"):
                autostart.ports_free()
        sock.close.assert_called_once()

    def test_identity_tracks_actual_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            for name in autostart.INPUTS:
                path = root / name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(name)
            module = root / "MODULE.bazel"
            module.write_text('http_archive(\n    name = "nativelink",\n    sha256 = "one",\n)\n')
            before = autostart.identity(root)
            module.write_text(module.read_text() + '\nbazel_dep(name = "unrelated", version = "2")\n')
            self.assertEqual(before, autostart.identity(root))
            (root / "tools/nativelink/config.py").write_text("changed")
            self.assertNotEqual(before, autostart.identity(root))

    def test_stale_pid_and_boot_identity(self):
        with mock.patch.object(autostart, "boot_id", return_value="current"), \
             mock.patch.object(autostart, "process_start", return_value="123"):
            self.assertFalse(autostart.alive({"boot": "old", "pid": 1, "start": "123"}))
            self.assertFalse(autostart.alive({"boot": "current", "pid": 1, "start": "456"}))
            self.assertTrue(autostart.alive({"boot": "current", "pid": 1, "start": "123"}))


if __name__ == "__main__":
    unittest.main()
