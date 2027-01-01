import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import unittest


class LauncherContractTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name) / "checkout with spaces"
        self.root.mkdir()
        arch = "amd64" if os.uname().machine == "x86_64" else "arm64"
        source = Path(options.launcher).read_text()
        self.cache_prefix = re.search(r"/pulsebeam/(bazelisk-[0-9.]+-)", source).group(1)
        probe = b"#!/usr/bin/env bash\nprintf '%s\\0' \"$BAZELISK_SKIP_WRAPPER\" \"$@\"\nexit \"${PROBE_EXIT:-0}\"\n"
        digest = hashlib.sha256(probe).hexdigest()
        self.launcher = self.root / "bazel"
        self.launcher.write_text(re.sub(r"sha=[0-9a-f]{64}", "sha=" + digest, source))
        self.launcher.chmod(0o755)
        (self.root / ".bazelrc").touch()
        cache = self.root / "cache"
        self.binary = cache / "pulsebeam" / (self.cache_prefix + arch) / "bazelisk"
        self.binary.parent.mkdir(parents=True)
        self.binary.write_bytes(probe)
        self.binary.chmod(0o755)
        home = self.root / "home"
        home.mkdir()
        runtime = self.root / "runtime-bin"
        runtime.mkdir()
        (runtime / "python3").symlink_to(sys.executable)
        tools = Path(options.bash).absolute().parent
        self.tls_dir = home / ".cache/pulsebeam/nativelink/v2/tls/gen-abcdefgh"
        self.tls_dir.mkdir(parents=True)
        self.env = {
            "HOME": str(home),
            "TLS_DIR": str(self.tls_dir),
            "PATH": str(runtime) + os.pathsep + str(tools),
            "XDG_CACHE_HOME": str(cache),
            "PULSEBEAM_NATIVELINK_AUTOSTART": "1",
            "AUTOSTART_LOG": str(self.root / "autostart.log"),
        }
        helper = self.root / "tools/nativelink/autostart.py"
        helper.parent.mkdir(parents=True)
        helper.write_text("import os, sys\nfrom pathlib import Path\n"
                          "Path(os.environ['AUTOSTART_LOG']).write_text('\\n'.join(sys.argv[1:]))\n"
                          "print('/nix/store/pinned-tools/bin')\nprint('/nix/store/pinned-pulsebeam-worker-runtime')\nprint('36')\n"
                          "print(os.environ['TLS_DIR'])\n")

    def run_launcher(self, *arguments, cwd=None, launcher=None):
        return subprocess.run([str(launcher or self.launcher), *arguments], env=self.env,
                              cwd=cwd, capture_output=True)

    def forwarded_arguments(self, result):
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        return [arg for arg in result.stdout.decode().split("\0")[:-1]
                if not arg.startswith("--experimental_disk_cache_gc_max_size=")]

    def test_disk_volume_and_disable(self):
        stat = self.root / "runtime-bin/stat"
        stat.write_text('#!/bin/sh\nif [ "$4" = "$HOME" ]; then echo 1000 4096 5; else echo 1000 4096 50; fi\n')
        stat.chmod(0o755)
        flag = "--experimental_disk_cache_gc_max_size="
        result = self.run_launcher("build", "--config=local", "--disk_cache", self.env["HOME"])
        self.assertIn(flag + "20480", result.stdout.decode().split("\0"))
        for args in [("test", "--disk_cache="), ("--ignore_all_rc_files", "build")]:
            self.assertNotIn(flag, self.run_launcher(*args).stdout.decode())

    def test_analysis_uses_the_build_cache_budget_without_starting_a_service(self):
        stat = self.root / "runtime-bin/stat"
        stat.write_text("#!/bin/sh\necho 1000 4096 500\n")
        stat.chmod(0o755)
        flag = "--experimental_disk_cache_gc_max_size="
        for command in ("aquery", "cquery", "print_action", "info", "config", "clean", "canonicalize-flags"):
            with self.subTest(command=command):
                args = ("--nosystem_rc", command, "--config=nativelink", flag + "3G")
                result = self.run_launcher(*args)
                self.assertEqual(self.forwarded_arguments(result), ["1", self.output_base, *args[:-1]])
                self.assertEqual([a for a in result.stdout.decode().split("\0") if a.startswith(flag)],
                                 [flag + "409600", flag + "3G"])
                self.assertFalse(self.bootstrap.exists())
        for args in [("query", "//:example"), ("aquery", "--disk_cache="), ("--bazelrc=custom", "cquery")]:
            self.assertNotIn(flag, self.run_launcher(*args).stdout.decode())

    def test_cache_default_precedes_explicit_override(self):
        stat = self.root / "runtime-bin/stat"
        flag = "--experimental_disk_cache_gc_max_size="
        for free, expected in [(500, 409600), (10, 40960), (0, 1)]:
            stat.write_text(f"#!/bin/sh\necho 1000 4096 {free}\n")
            stat.chmod(0o755)
            for mode in ("local", "nativelink"):
                result = self.run_launcher("build", "--config=" + mode, flag + "3G")
                self.assertEqual([a for a in result.stdout.decode().split("\0") if a.startswith(flag)],
                                 [flag + str(expected), flag + "3G"])

    @property
    def output_base(self):
        return f"--output_base={self.root}/.bazel/output"

    @property
    def service_properties(self):
        return ["--remote_executor=grpcs://127.0.0.1:50051", "--remote_cache=grpcs://127.0.0.1:50051",
                f"--tls_certificate={self.tls_dir}/ca.pem", f"--tls_client_certificate={self.tls_dir}/client.pem",
                f"--tls_client_key={self.tls_dir}/client.key",
                "--remote_default_exec_properties=pulsebeam-host-tools=/nix/store/pinned-tools/bin",
                "--remote_default_exec_properties=pulsebeam-runtime=/nix/store/pinned-pulsebeam-worker-runtime", "--jobs=36"]

    @property
    def siso_properties(self):
        prefix = "--//crates/pulsebeam-libwebrtc-sys:"
        return [prefix + "reapi=grpcs://127.0.0.1:50051", prefix + f"reapi_tls_dir={self.tls_dir}",
                prefix + "reapi_runtime=/nix/store/pinned-pulsebeam-worker-runtime"]

    @property
    def bootstrap(self):
        return Path(self.env["AUTOSTART_LOG"])

    def test_default_output_stays_in_checkout_from_nested_directory(self):
        nested = self.root / "package"
        nested.mkdir()
        result = self.run_launcher("info", "output_base", cwd=nested)
        self.assertEqual(self.forwarded_arguments(result),
                         ["1", self.output_base, "info", "output_base"])

    def test_symlinked_launcher_uses_real_checkout(self):
        link = self.root.parent / "bazel-link"
        link.symlink_to(self.launcher)
        self.assertEqual(self.forwarded_arguments(self.run_launcher("--version", launcher=link)),
                         ["1", "--version"])
        result = self.run_launcher("version", launcher=link)
        self.assertEqual(self.forwarded_arguments(result),
                         ["1", self.output_base, "version"])

    def test_normal_host_and_exact_argument_forwarding(self):
        arguments = ["--output_base=/tmp/with spaces", "test", "--config=local", "//:example", "--test_arg=quote ' \""]
        result = self.run_launcher(*arguments)
        self.assertEqual(self.forwarded_arguments(result),
                         ["1", self.output_base, *arguments])
        self.assertFalse(Path(self.env["AUTOSTART_LOG"]).exists())

    def test_startup_values_and_informational_commands_are_forwarded_without_autostart(self):
        for args in (("--bazelrc", "build", "version"),
                     ("--output_base", "run", "info", "build"),
                     ("--host_jvm_profile", "test", "version"),
                     ("--bazelrc=build", "query", "build")):
            with self.subTest(args=args):
                self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)),
                                 ["1", self.output_base, *args])
                self.assertFalse(Path(self.env["AUTOSTART_LOG"]).exists())

    def test_boolean_startup_flags_do_not_consume_command(self):
        args = ("--host_jvm_debug", "--idle_server_tasks", "build", "--config=nativelink", "//:example")
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)),
                         ["1", self.output_base, *args[:3], *self.service_properties, *self.siso_properties, *args[3:]])
        self.assertTrue(Path(self.env["AUTOSTART_LOG"]).exists())

    def test_local_config_follows_actual_command_not_matching_startup_value(self):
        args = ("--bazelrc", "run", "run", "//tools/nativelink:server")
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)),
                         ["1", self.output_base, *args, "--config=local"])
        self.assertFalse(Path(self.env["AUTOSTART_LOG"]).exists())

    def test_arm_stays_local_and_rejects_explicit_managed_route(self):
        commands = self.root / "bin"
        commands.mkdir()
        uname = commands / "uname"
        uname.write_text('#!/usr/bin/env bash\nif [[ "$1" == -m ]]; then echo aarch64; else echo Linux; fi\n')
        uname.chmod(0o755)
        self.env["PATH"] = str(commands) + os.pathsep + self.env["PATH"]
        arm_binary = self.binary.parent.parent / (self.cache_prefix + "arm64") / "bazelisk"
        arm_binary.parent.mkdir(exist_ok=True)
        arm_binary.write_bytes(self.binary.read_bytes())
        arm_binary.chmod(0o755)
        args = ("--nosystem_rc", "build", "--config=release", "//:example")
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)), ["1", self.output_base, *args])
        args = ("--nosystem_rc", "build", "//:example")
        result = self.run_launcher(*args)
        self.assertEqual(self.forwarded_arguments(result), ["1", self.output_base, *args])
        self.assertIn(b"requires Linux x86_64", result.stderr)
        result = self.run_launcher("test", "--config=nativelink", "//:example")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"requires Linux x86_64", result.stderr)
        self.assertFalse(self.bootstrap.exists())

    def test_retirement_lock_blocks_builds_without_leaving_per_worktree_files(self):
        key = hashlib.sha256(os.fsencode(str(self.root.resolve()))).hexdigest()[:2]
        lock = Path(self.env["HOME"]) / ".cache/dev/worktree-locks" / key
        lock.parent.mkdir(parents=True)
        with lock.open("w") as stream:
            fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_launcher("test")
            self.assertEqual(result.returncode, 75)
        self.assertEqual(self.forwarded_arguments(self.run_launcher("version")),
                         ["1", self.output_base, "version"])
        self.assertEqual([entry.name for entry in lock.parent.iterdir()], [key])

    def test_build_commands_pin_worker_tools_and_preserve_user_arguments(self):
        for command in ("build", "test", "run", "coverage"):
            with self.subTest(command=command):
                args = ("--config=nativelink", "--jobs=7", "--remote_default_exec_properties=cpu_count=2", "//:example")
                result = self.run_launcher(command, *args)
                self.assertEqual(self.forwarded_arguments(result), [
                    "1", self.output_base, command, *self.service_properties, *self.siso_properties, *args,
                ])
                self.assertEqual(Path(self.env["AUTOSTART_LOG"]).read_text().splitlines(), [
                    "--workspace", str(self.root), "--bazelisk", str(self.binary),
                    "--output-base", str(self.root / ".bazel/output"), "--print-session",
                ])
                Path(self.env["AUTOSTART_LOG"]).unlink()

    def test_local_or_external_service_does_not_autostart(self):
        options = [
            ("info", "output_base"),
            ("test", "--config=local"),
            ("build", "--config", "local"),
            ("build", "--remote_executor=grpc://127.0.0.1:50052", "--remote_cache=grpc://127.0.0.1:50052",
             "--//crates/pulsebeam-libwebrtc-sys:reapi=grpc://127.0.0.1:50052"),
            ("run", "//tools/nativelink:server"),
        ]
        for args in options:
            with self.subTest(args=args):
                self.forwarded_arguments(self.run_launcher(*args))
                self.assertFalse(Path(self.env["AUTOSTART_LOG"]).exists())

    def test_split_config_has_same_service_needs_as_equals_form(self):
        for config in ("local", "nativelink", "webrtc-cache", "webrtc-reapi"):
            for split in (False, True):
                with self.subTest(config=config, split=split):
                    args = ["build"]
                    args.extend(["--config", config] if split else [f"--config={config}"])
                    properties = [] if config == "local" else self.siso_properties
                    if config == "nativelink":
                        properties = self.service_properties + properties
                    self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)),
                                     ["1", self.output_base, args[0], *properties, *args[1:]])
                    self.assertEqual(self.bootstrap.exists(), config != "local")
                    self.bootstrap.unlink(missing_ok=True)

    def test_local_webrtc_still_starts_bazel_coordinator(self):
        args = ("--config=nativelink", "--//crates/pulsebeam-libwebrtc-sys:executor=local")
        self.assertEqual(self.forwarded_arguments(self.run_launcher("build", *args)),
                         ["1", self.output_base, "build", *self.service_properties, *args])
        self.assertTrue(self.bootstrap.exists())

    def test_manual_service_bootstraps_locally(self):
        args = ("run", "--config=nativelink", "//tools/nativelink:server", "--", "--manual-plaintext")
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)),
                         ["1", self.output_base, *args[:3], "--config=local", *args[3:]])
        self.assertFalse(self.bootstrap.exists())

    def test_local_escape_never_starts_service_in_either_order(self):
        for configs in (("--config=local", "--config=nativelink"), ("--config=nativelink", "--config=local")):
            args = ("--nosystem_rc", "run", *configs, "//:example", "--", "--config=nativelink")
            result = self.forwarded_arguments(self.run_launcher(*args))
            fence = result.index("--")
            self.assertEqual(result[fence - 2:fence].count("--config=local"), 1)
            self.assertEqual(result[fence + 1:], ["--config=nativelink"])
            self.assertFalse(self.bootstrap.exists())
        args = ("test", "--config=local", "--remote_executor", "grpc://127.0.0.1:50052")
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)), ["1", self.output_base, *args, "--config=local"])
        self.assertFalse(self.bootstrap.exists())

    def test_custom_transport_never_borrows_managed_credentials(self):
        prefix = "--//crates/pulsebeam-libwebrtc-sys:"
        for args in (("build", "--config=webrtc-cache", prefix + "reapi=grpc://127.0.0.1:50051"),
                     ("test", "--config=nativelink", "--remote_executor=grpcs://other:1234",
                      "--config=webrtc-reapi", prefix + "reapi", "grpc://127.0.0.1:50052"),
                     ("test", "--remote_executor=grpcs://other:1234"),
                     ("test", "--remote_header=x=y")):
            args = ("--nosystem_rc", *args)
            with self.subTest(args=args):
                self.assertEqual(self.forwarded_arguments(self.run_launcher(*args)), ["1", self.output_base, *args])
                self.assertFalse(self.bootstrap.exists())
        self.env["PULSEBEAM_NATIVELINK_AUTOSTART"] = "0"
        result = self.run_launcher("test", "--config=webrtc-reapi")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"Manual WebRTC cache/REAPI requires", result.stderr)
        result = self.run_launcher("test", "--config=nativelink")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"Manual NativeLink requires", result.stderr)
        self.assertFalse(self.bootstrap.exists())

    def test_default_full_route_is_equivalent_to_explicit_with_project_rc(self):
        startup = ("--nosystem_rc", "--bazelrc", str(self.root / ".bazelrc"))
        for command in ("build", "test", "run"):
            args = ("--jobs", "7", "//:example", "--", "--config=local")
            with self.subTest(command=command):
                result = self.forwarded_arguments(self.run_launcher(*startup, command, *args))
                self.assertEqual(result, ["1", self.output_base, *startup, command,
                                         "--config=nativelink", *self.service_properties, *self.siso_properties, *args])
                self.assertTrue(self.bootstrap.exists())
                self.bootstrap.unlink()

    def test_user_rc_profiles_nonbuild_ci_and_disabled_autostart_preempt_default(self):
        for args in (("--bazelrc", "custom", "build"),
                     ("--bazelrc=/dev/null", "test"), ("--ignore_all_rc_files", "run"),
                     ("--noworkspace_rc", "test"), ("test", "--config=unknown"),
                     ("test", "--config=release"), ("build", "--config=profile"),
                     ("coverage", "//:example"), ("query", "//:example")):
            argv = ("--nosystem_rc", *args)
            self.assertEqual(self.forwarded_arguments(self.run_launcher(*argv)), ["1", self.output_base, *argv])
            self.assertFalse(self.bootstrap.exists())
        home_rc = Path(self.env["HOME"]) / ".bazelrc"
        home_rc.write_text("build --remote_executor=grpcs://other:1234\n")
        argv = ("--nosystem_rc", "test")
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*argv)), ["1", self.output_base, *argv])
        self.assertFalse(self.bootstrap.exists())
        self.forwarded_arguments(self.run_launcher("--nosystem_rc", "--nohome_rc", "test"))
        self.assertTrue(self.bootstrap.exists())
        self.bootstrap.unlink()
        home_rc.unlink()
        self.env["CI"] = "true"
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*argv)), ["1", self.output_base, *argv])
        self.assertFalse(self.bootstrap.exists())
        self.forwarded_arguments(self.run_launcher(*argv, "--config=nativelink", "--remote_download_regex=.*testlogs/.*"))
        self.assertTrue(self.bootstrap.exists())
        self.bootstrap.unlink()
        del self.env["CI"]
        self.env["PULSEBEAM_NATIVELINK_AUTOSTART"] = "0"
        self.assertEqual(self.forwarded_arguments(self.run_launcher(*argv)), ["1", self.output_base, *argv])
        self.assertFalse(self.bootstrap.exists())

    def test_only_implicit_bootstrap_failure_falls_back_and_never_retries_bazel(self):
        self.env["PROBE_EXIT"] = "42"
        args = ("--nosystem_rc", "test", "//:example")
        result = self.run_launcher(*args)
        self.assertEqual(result.returncode, 42)
        self.assertEqual(result.stderr, b"")
        self.assertEqual(result.stdout.decode().split("\0").count("//:example"), 1)
        self.assertIn("--remote_executor=grpcs://127.0.0.1:50051", result.stdout.decode().split("\0"))
        helper = self.root / "tools/nativelink/autostart.py"
        helper.write_text("raise SystemExit('service failed')\n")
        result = self.run_launcher(*args)
        self.assertEqual(result.returncode, 42)
        self.assertEqual(result.stderr.decode().splitlines(), ["NativeLink unavailable; using local Bazel: service failed"])
        self.assertEqual([a for a in result.stdout.decode().split("\0")[:-1]
                          if not a.startswith("--experimental_disk_cache_gc_max_size=")], ["1", self.output_base, *args])

    def test_autostart_failure_stops_bazel(self):
        helper = self.root / "tools/nativelink/autostart.py"
        helper.write_text("raise SystemExit('service failed')\n")
        result = self.run_launcher("build", "--config=nativelink", "//:example")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"service failed", result.stderr)
        self.assertEqual(result.stdout, b"")

    def test_invalid_worker_identity_stops_bazel(self):
        helper = self.root / "tools/nativelink/autostart.py"
        helper.write_text("import os\nprint('bad-identity')\nprint('/nix/store/pinned-pulsebeam-worker-runtime')\nprint('36')\nprint(os.environ['TLS_DIR'])\n")
        result = self.run_launcher("build", "--config=nativelink", "//:example")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"invalid host-tools identity", result.stderr)
        self.assertEqual(result.stdout, b"")

    def test_corrupt_cached_launcher_fails_actionably(self):
        self.binary.write_bytes(b"corrupt")
        result = self.run_launcher("test")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"Corrupt launcher: remove", result.stderr)
        self.assertIn(str(self.binary).encode(), result.stderr)

    def test_unsupported_host_fails_before_bootstrap(self):
        commands = self.root / "bin"
        commands.mkdir()
        uname = commands / "uname"
        uname.write_text('#!/usr/bin/env bash\nif [[ "$1" == -m ]]; then echo x86_64; else echo FreeBSD; fi\n')
        uname.chmod(0o755)
        self.env["PATH"] = str(commands) + os.pathsep + self.env["PATH"]
        result = self.run_launcher("test")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"Bazel bootstrap supports Linux and macOS", result.stderr)


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("--launcher", required=True)
    parser.add_argument("--bash", required=True)
    options, arguments = parser.parse_known_args()
    unittest.main(argv=[__file__, *arguments])
