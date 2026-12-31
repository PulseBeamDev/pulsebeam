"""Contract for isolated simulation selection, exceptions and seed replay."""

from contextlib import redirect_stderr, redirect_stdout
import importlib.util
import hashlib
import json
from io import StringIO
import os
from pathlib import Path
import shlex
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch


SPEC = importlib.util.spec_from_file_location(
    "run_simulations", Path(__file__).resolve().parents[1] / "run-simulations.py"
)
RUNNER = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(RUNNER)

EXCEPTION = "tests::webrtc_runtime::webrtc_agents_prove_media_topics_reconnect_and_close"
FAST = "tests::smoke"
SLOW = "tests::slow::pressure"
IGNORED = "tests::exploration"
ENCODED_CLAIM = {
    "predicate": "source_frames_received",
    "source_endpoint": "libwebrtc", "receiver_endpoint": "libwebrtc",
    "source_slot": 1, "receiver_slot": 2, "source_generation": 2, "receiver_generation": 1,
    "direction": "publish_to_subscribe", "path": "single_node",
    "grade": "encoded", "fault": "corrupt_h264_payload", "sample_min_frames": 3,
}


class SimulationRunnerContract(unittest.TestCase):
    def invoke(self, *args, failing=(), claim_input=None):
        executed = []
        self.search_modes = []
        self.stack_sizes = set()
        output = StringIO()

        def run(command, trace, **kwargs):
            if "--list" in command:
                names = [IGNORED] if "--ignored" in command else [EXCEPTION, FAST, SLOW, IGNORED]
                trace.write("".join(f"{name}: test\n" for name in names))
                return 0, None, 1
            name = command[2]
            self.search_modes.append(kwargs["env"].get("PULSEBEAM_HISTORY_SEARCH"))
            self.stack_sizes.add(kwargs["env"].get("RUST_MIN_STACK"))
            executed.append((name, kwargs["env"].get("PULSEBEAM_SIM_SEED"), command))
            trace.write(f"complete trace for {name}\n")
            trace.write("[simulation-generated] budget=20 accepted=28 rejected=0 failed=0\n")
            if claim_input is not None:
                Path(kwargs["env"]["PULSEBEAM_SIM_MEDIA_CLAIMS"]).write_text(claim_input)
            return int(name in failing), "exit" if name in failing else None, 2

        with tempfile.TemporaryDirectory() as temp, \
             patch.dict(os.environ, {"TEST_UNDECLARED_OUTPUTS_DIR": temp, "TEST_TMPDIR": temp}), \
             patch.object(RUNNER.sys, "argv", ["runner", str(Path(temp) / "fake-libtest"), "--jobs", "1", *args]), \
             patch.object(RUNNER, "run_process", side_effect=run), \
             redirect_stdout(output), redirect_stderr(output):
            (Path(temp) / "fake-libtest").write_text("fixture executable")
            try:
                status = RUNNER.main()
            except SystemExit as error:
                status = error.code
            self.traces = [path.read_text() for path in Path(temp).rglob("*.log")]
            self.child_outputs = list(Path(temp).glob("simulations/run-*/case-*/outputs"))
            manifests = list(Path(temp).rglob("manifest.json"))
            self.manifest = json.loads(manifests[0].read_text()) if manifests else None
            self.replays = [json.loads(path.read_text()) for path in Path(temp).glob("simulations/run-*/case-*/replay.json")]
            self.results = [json.loads(path.read_text()) for path in Path(temp).glob("simulations/run-*/case-*/result.json")]
        return status, executed, output.getvalue()

    def test_replay_rejects_unsupported_versions_without_discovery(self):
        status, _, output = self.invoke("--exact", "--filter", FAST)
        self.assertEqual(status, 0, output)
        replay, = self.replays
        with tempfile.TemporaryDirectory() as temp:
            for version in (1, 2, 3, 4, True, float(RUNNER.Bundle.replay_version)):
                with self.subTest(version=version):
                    RUNNER.write_json(Path(temp) / "replay.json", replay | {"version": version})
                    status, executed, output = self.invoke("--replay-bundle", temp)
                    self.assertEqual(status, 1, output)
                    self.assertIn("unsupported replay bundle version", output)
                    self.assertEqual(executed, [])
                    self.assertEqual(self.manifest["status"], "infrastructure")
                    self.assertEqual(self.manifest["discovery"], [])

    def test_advisory_search_is_explicit_captured_and_does_not_leak_from_environment(self):
        with patch.dict(os.environ, {"PULSEBEAM_HISTORY_SEARCH": "wrong"}):
            status, _, output = self.invoke("--filter", FAST, "--history-search", "guided")
            self.assertEqual(status, 0, output)
            self.assertEqual(self.search_modes, ["guided"])
            self.assertEqual(self.manifest["selection"]["history_search"], "guided")
            self.assertEqual(self.replays[0]["selection"]["history_search"], "guided")
            status, _, output = self.invoke("--filter", FAST)
            self.assertEqual(status, 0, output)
            self.assertEqual(self.search_modes, [None])
            self.assertEqual(self.manifest["selection"]["history_search"], "off")
        status, _, _ = self.invoke("--history-search", "guided", "--seeds", "2")
        self.assertEqual(status, 2)

    def test_success_keeps_host_timings_after_trace_cleanup(self):
        status, _, output = self.invoke("--filter", FAST)
        self.assertEqual(status, 0, output)
        self.assertEqual(self.traces, [])
        self.assertEqual(self.manifest["cases"][0], self.results[0])
        self.assertEqual(set(self.manifest["timings"]), {
            "discovery_wall_seconds", "campaign_wall_seconds", "child_wall_seconds",
            "reporting_wall_seconds", "runner_wall_seconds",
        })
        self.assertTrue(all(value >= 0 for value in self.manifest["timings"].values()))
        self.assertTrue(all(item["wall_seconds"] >= 0 for item in self.manifest["discovery"]))
        self.assertGreaterEqual(self.results[0]["evidence_wall_seconds"], 0)
        self.assertIn("[simulation-timing]", output)

    def test_reached_claim_survives_success_cleanup_without_rerun(self):
        status, executed, output = self.invoke("--filter", FAST, claim_input=json.dumps([ENCODED_CLAIM]))
        self.assertEqual(status, 0, output)
        self.assertEqual(len(executed), 1)
        self.assertEqual(self.traces, [])
        self.assertEqual(self.child_outputs, [])
        self.assertEqual(self.results[0], self.manifest["cases"][0])
        self.assertEqual(self.results[0]["media_receipt"], {
            "version": 1, "claims": [ENCODED_CLAIM], "runtime_sha256": self.manifest["proof"]["sha256"],
        })
        self.assertNotIn("media_receipt", self.replays[0])

    def test_failed_child_does_not_earn_claim(self):
        status, _, output = self.invoke("--filter", FAST, failing=[FAST], claim_input=json.dumps([ENCODED_CLAIM]))
        self.assertEqual(status, 1, output)
        self.assertNotIn("media_receipt", self.results[0])
        self.assertEqual(len(self.traces), 1)

    def test_rejects_untyped_or_unbounded_success_claims(self):
        for data in (json.dumps([ENCODED_CLAIM | {"sample_min_frames": True}]),
                     json.dumps([ENCODED_CLAIM | {"grade": "decoded"}]),
                     json.dumps([ENCODED_CLAIM | {"grade": "displayed"}]),
                     json.dumps([ENCODED_CLAIM | {"credential": "sensitive"}]),
                     " " * (16 * 1024 + 1)):
            with self.subTest(size=len(data)):
                status, _, output = self.invoke("--filter", FAST, claim_input=data)
                self.assertEqual(status, 1, output)
                self.assertIn("invalid media receipt", output)
                self.assertNotIn("sensitive", output)
                self.assertNotIn("media_receipt", self.results[0])

    def test_exact_exception_does_not_exclude_other_cases(self):
        status, executed, output = self.invoke("--skip", EXCEPTION)
        self.assertEqual(status, 0)
        self.assertEqual([item[0] for item in executed], [FAST, SLOW])
        self.assertIn(f"SKIP {EXCEPTION}", output)
        self.assertIn("explicit --skip selection", output)
        self.assertEqual(executed[0][2][1:], ["--exact", FAST, "--nocapture", "--test-threads=1"])

    def test_partition_exclusion_retains_other_cases_and_rejects_stale_prefix(self):
        status, executed, output = self.invoke("--exclude-prefix", "tests::webrtc_runtime::")
        self.assertEqual(status, 0, output)
        self.assertEqual([item[0] for item in executed], [FAST, SLOW])
        self.assertEqual(self.manifest["selection"]["exclude_prefix"], ["tests::webrtc_runtime::"])
        status, executed, output = self.invoke("--exclude-prefix", "tests::nonexistent::")
        self.assertEqual(status, 1, output)
        self.assertEqual(executed, [])
        self.assertIn("no non-ignored cases belong to partition", output)

    def test_bundles_keep_their_replay_owner(self):
        for target in ("membership_replay", "tcp_replay", "iterate"):
            owner = f"//crates/pulsebeam-simulator:{target}"
            with patch.dict(os.environ, {"RUST_MIN_STACK": "2097152"}):
                status, _, output = self.invoke("--replay-target", owner)
            self.assertEqual(status, 0, output)
            self.assertEqual(self.stack_sizes, {"8388608" if target == "iterate" else "2097152"})
            self.assertEqual(self.manifest["replay_target"], owner)
            self.assertTrue(all(replay["replay_target"] == owner for replay in self.replays))
            self.assertTrue(all(owner in case["replay"] for case in self.manifest["cases"]))

    def test_retired_modes_fail_instead_of_silently_changing_selection(self):
        for mode in ["fast", "slow", "all"]:
            status, executed, output = self.invoke("--mode", mode)
            self.assertEqual(status, 2, output)
            self.assertEqual(executed, [])
            self.assertIn("unrecognized arguments", output)

    def test_explicit_opt_in_runs_exception_and_propagates_failure(self):
        status, executed, output = self.invoke(
            "--skip", EXCEPTION, "--run-skipped", "--filter", EXCEPTION,
            "--seed", "4711", failing=[EXCEPTION],
        )
        self.assertEqual(status, 1)
        self.assertEqual([(item[0], item[1]) for item in executed], [(EXCEPTION, "4711")])
        self.assertIn(f"FAIL {EXCEPTION}", output)
        self.assertTrue(self.replays[0]["selection"]["run_skipped"])
        self.assertEqual(self.replays[0]["selection"]["from_seed"], 4711)
        self.assertIn("--replay-bundle", output)
        self.assertNotIn("SKIP ", output)

    def test_skipped_only_selection_is_not_a_success(self):
        status, executed, output = self.invoke("--skip", EXCEPTION, "--filter", EXCEPTION)
        self.assertEqual(status, 2)
        self.assertEqual(executed, [])
        self.assertIn("no non-ignored simulations", output)

    def test_exact_selection_and_seed_window_remain_intact(self):
        status, executed, _ = self.invoke("--skip", EXCEPTION, "--exact", "--filter", SLOW, "--seed", "0", "--seeds", "2")
        self.assertEqual(status, 0)
        self.assertEqual([(item[0], item[1]) for item in executed], [(SLOW, "0"), (SLOW, "1")])

    def test_exact_batch_keeps_seed_windows_and_single_case_replays(self):
        status, executed, output = self.invoke("--exact", "--filter", SLOW, "--filter", FAST,
                                               "--seed", "0", "--seeds", "2", failing=[SLOW])
        self.assertEqual(status, 1, output)
        self.assertEqual([(case, seed) for case, seed, _ in executed],
                         [(FAST, "0"), (SLOW, "0"), (FAST, "1"), (SLOW, "1")])
        self.assertEqual(len(self.manifest["discovery"]), 2)
        self.assertEqual(self.manifest["selection"]["filter"], [SLOW, FAST])
        self.assertCountEqual([(r["selection"]["filter"], r["selection"]["from_seed"]) for r in self.replays],
                              [(FAST, 0), (SLOW, 0), (FAST, 1), (SLOW, 1)])
        self.assertIn(f"FAIL {SLOW} seed=0", output)
        self.assertIn(f"PASS {FAST} seed=1", output)

    def test_exact_batch_rejects_partial_or_ambiguous_selection_before_any_case_runs(self):
        for extra in (["--exact", "--filter", "missing"], ["--exact", "--filter", IGNORED],
                      ["--exact", "--filter", SLOW, "--skip", SLOW],
                      ["--exact", "--filter", SLOW, "--exclude-prefix", "tests::slow::"],
                      ["--filter", SLOW], ["--exact", "--filter", FAST]):
            with self.subTest(extra=extra):
                status, executed, output = self.invoke("--filter", FAST, *extra)
                self.assertNotEqual(status, 0, output)
                self.assertEqual(executed, [])

    def test_without_exception_configuration_native_case_is_selected(self):
        status, executed, output = self.invoke()
        self.assertEqual(status, 0)
        self.assertEqual({item[0] for item in executed}, {FAST, SLOW, EXCEPTION})
        self.assertNotIn("mode", self.manifest["selection"])
        self.assertNotIn("SKIP ", output)
        self.assertTrue(all(item["seed_selection"] == "authored-default" and item["seed"] is None
                            for item in self.manifest["cases"]))

    def test_concise_result_and_replay_are_reported_outside_child(self):
        status, executed, output = self.invoke("--filter", FAST, "--seed", "4711")
        self.assertEqual(status, 0)
        self.assertEqual(len(executed), 1)
        self.assertIn("[simulation-run] cases=1 seeds=1 jobs=1", output)
        self.assertRegex(output, rf"\[simulation-result\] PASS {FAST} seed=4711 wall_seconds=\d+\.\d{{3}}")
        self.assertGreaterEqual(self.results[0]["wall_seconds"], 0)
        self.assertEqual(self.replays[0]["selection"]["from_seed"], 4711)
        self.assertEqual(self.replays[0]["selection"]["filter"], FAST)
        self.assertIn("--replay-bundle", output)
        self.assertNotIn("complete trace", output)
        self.assertIn("[simulation-generated] budget=20 accepted=28 rejected=0 failed=0", output)
        self.assertEqual(self.traces, [])

    def test_complete_failure_trace_is_retained_and_attributable(self):
        status, _, output = self.invoke("--filter", FAST, "--seed", "4711", failing=[FAST])
        self.assertEqual(status, 1)
        self.assertIn("Failure trace:", output)
        self.assertEqual(len(self.traces), 1)
        self.assertIn(f"case={FAST} seed=4711", self.traces[0])
        self.assertIn(f"complete trace for {FAST}", self.traces[0])

    def test_explicit_diagnostics_emit_successful_traces(self):
        status, _, output = self.invoke("--filter", FAST, "--show-output")
        self.assertEqual(status, 0)
        self.assertLess(output.index("complete trace"), output.index("[simulation-result] PASS"))
        self.assertEqual(self.traces, [])

    def test_exact_selection_does_not_silently_match_a_prefix(self):
        status, executed, _ = self.invoke("--filter", "tests::smo", "--exact")
        self.assertEqual(status, 2)
        self.assertEqual(executed, [])
        status, executed, _ = self.invoke("--filter", FAST, "--exact")
        self.assertEqual(status, 0)
        self.assertEqual([item[0] for item in executed], [FAST])

    def test_inherited_replay_seed_is_reported(self):
        with patch.dict(os.environ, {"PULSEBEAM_SIM_SEED": "73"}):
            status, executed, output = self.invoke("--filter", FAST)
        self.assertEqual(status, 0)
        self.assertEqual(executed[0][1], "73")
        self.assertIn("seed=73", output)
        self.assertEqual(self.replays[0]["selection"]["from_seed"], 73)

    def test_invalid_host_deadlines_fail_before_execution(self):
        for option in ["--discovery-timeout", "--case-timeout"]:
            for value in ["0", "-1", "nan", "inf"]:
                with self.subTest(option=option, value=value):
                    status, executed, output = self.invoke(option, value)
                    self.assertEqual(status, 2)
                    self.assertEqual(executed, [])
                    self.assertIn("host deadlines must be finite and positive", output)

    def test_invalid_seed_window_fails_before_execution(self):
        status, executed, output = self.invoke("--seed", str(2**64 - 1), "--seeds", "2")
        self.assertEqual(status, 2)
        self.assertEqual(executed, [])
        self.assertIn("unsigned 64-bit integer", output)


# The two cases rendezvous through a FIFO. They cannot complete in one worker,
# and distinct PIDs prove that global clock/RNG hooks never share a process.
LIBTEST = '''import hashlib
import os
from pathlib import Path
import sys
import signal
import subprocess

names = ["tests::first", "tests::second"]
blocked = os.environ.get("BLOCK_PROCESS")
if blocked == ("discovery" if "--list" in sys.argv else "case"):
    # The descendant acknowledges startup before the parent blocks, so cleanup
    # is checked on a process that existed, not an unobserved attempted spawn.
    descendant = subprocess.Popen([sys.executable, "-c",
        "import os,signal; print(os.getpid(), flush=True); signal.pause()"],
        stdout=subprocess.PIPE, text=True)
    Path(os.environ["DESCENDANT_PID"]).write_text(descendant.stdout.readline())
    print("blocked " + blocked, flush=True)
    signal.pause()

if "--list" in sys.argv:
    if os.environ.get("MUTATE_HISTORY"):
        Path(os.environ["MUTATE_HISTORY"]).write_text("changed after capture")
    if os.environ.get("FAIL_DISCOVERY"):
        print("discovery failure context", file=sys.stderr)
        sys.exit(9)
    if "--ignored" not in sys.argv:
        for name in names:
            print(name + ": test")
        if os.environ.get("REMOVE_AFTER_DISCOVERY"):
            Path(sys.argv[0]).unlink()
    sys.exit(0)
assert sys.argv[1:] in [["--exact", name, "--nocapture", "--test-threads=1"] for name in names]
name = sys.argv[2]
if os.environ.get("EXPECT_INCIDENT_CLI"):
    assert os.environ["PULSEBEAM_INCIDENT_CLI"] == os.environ["EXPECT_INCIDENT_CLI"]
if os.environ.get("RENDEZVOUS"):
    if name == names[0]:
        with open(os.environ["RENDEZVOUS"], "w") as pipe:
            pipe.write("ready")
    else:
        with open(os.environ["RENDEZVOUS"]) as pipe:
            assert pipe.read() == "ready"
print("[scoreboard] case=" + name + " pid=" + str(os.getpid()))
print("stderr evidence", file=sys.stderr)
outputs = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
assert Path(os.environ["TMPDIR"]) == Path(os.environ["TEST_TMPDIR"]) == outputs / "scratch"
if os.environ.get("EXPECT_HISTORY"):
    history = Path(os.environ["PULSEBEAM_SIM_HISTORY"]).read_text()
    assert history == os.environ["EXPECT_HISTORY"], history
    pid = os.getppid() if os.environ.get("WRONG_PROCESS") else os.getpid()
    digest = hashlib.sha256(history.encode()).hexdigest()
    if os.environ.get("WRONG_INPUT"):
        digest = "0" * 64
    (outputs / "concrete-replay.receipt").write_text(f"history {pid} {digest}\\n")
    print("captured history=" + history)
    if os.environ.get("EXPECT_ARTIFACTS"):
        assert os.environ["RUST_LOG"] == "off"
        (outputs / "scenario.json").write_text('{"scenario": "diagnostics"}')
        (Path(os.environ["TEST_TMPDIR"]) / "nearby.history").write_text(history)
if os.environ.get("EMIT_HISTORY"):
    outputs = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    (outputs / "claim.original.history").write_text("original history")
    (outputs / "claim.nearby.history").write_text("nearby semantic variation")
    (Path(os.environ["TEST_TMPDIR"]) / "unrelated.reduced.history").write_text("not the replay input")
    (outputs / "claim.reduced.history").write_text(os.environ["EMIT_HISTORY"])
    if os.environ.get("EXTRA_REDUCTION"):
        (outputs / "second.reduced.history").write_text("ambiguous reduction")
if os.environ.get("EXPECT_SCENARIO"):
    incident = Path(os.environ["PULSEBEAM_SIM_PROPERTY_INCIDENT"]).read_text()
    assert incident == os.environ["EXPECT_SCENARIO"], incident
    digest = hashlib.sha256(incident.encode()).hexdigest()
    (outputs / "concrete-replay.receipt").write_text(f"property {os.getpid()} {digest}\\n")
    print("reproduced original and reduced scenario")
if os.environ.get("EMIT_SCENARIO"):
    outputs = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    (outputs / "property-incident.scenario.json").write_text(os.environ["EMIT_SCENARIO"])
if os.environ.get("LINK_ARTIFACT"):
    (Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]) / "linked-artifact").symlink_to(os.environ["LINK_ARTIFACT"])
if os.environ.get("FAIL_CASE") == name:
    print("full failure context\\n" * 100)
    sys.exit(7)
'''


class SimulationProcessesContract(unittest.TestCase):
    def setUp(self):
        # A Bazel sandbox can put the pinned interpreter beyond Linux's shebang limit.
        # Keep one short alias for both the original fixture and its portable replay.
        interpreter_dir = self.enterContext(tempfile.TemporaryDirectory(dir="/tmp"))
        self.interpreter = Path(interpreter_dir) / "py"
        self.interpreter.symlink_to(sys.executable)

    def run_fixture(self, root, *args, env=None, standalone=False):
        binary = root / "libtest"
        if not binary.exists():
            binary.write_text(f"#!{self.interpreter}\n" + LIBTEST)
            binary.chmod(0o755)
        environment = os.environ | {"TEST_TMPDIR": str(root), "TEST_UNDECLARED_OUTPUTS_DIR": str(root)} | (env or {})
        if standalone:
            environment.pop("TEST_UNDECLARED_OUTPUTS_DIR", None)
            environment.pop("TEST_TMPDIR", None)
        return subprocess.run(
            [sys.executable, str(Path(RUNNER.__file__)), str(binary), *args],
            env=environment,
            capture_output=True, text=True, timeout=20,
        )

    def test_batch_replays_together_but_concrete_history_stays_single_case(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            batch = ["--exact", "--filter", "tests::first", "--filter", "tests::second", "--jobs", "2"]
            result = self.run_fixture(root, *batch)
            self.assertEqual(result.returncode, 0, result.stderr)
            run, = (root / "simulations").iterdir()
            replay = self.run_fixture(root, "--replay-bundle", str(run))
            self.assertEqual(replay.returncode, 0, replay.stderr)
            self.assertIn("PASS tests::first seed=committed", replay.stdout)
            self.assertIn("PASS tests::second seed=committed", replay.stdout)
            history = root / "input.history"
            history.write_text("single")
            invalid = self.run_fixture(root, *batch, env={"PULSEBEAM_SIM_HISTORY": str(history)})
            self.assertNotEqual(invalid.returncode, 0)
            self.assertIn("one exact case", invalid.stderr)

    def test_host_deadlines_fail_and_terminate_descendants(self):
        for blocked, option in [("discovery", "--discovery-timeout"), ("case", "--case-timeout")]:
            with self.subTest(blocked=blocked), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                pid_file = root / "descendant.pid"
                result = self.run_fixture(
                    root, "--exact", "--filter", "tests::first", "--seed", "73", option, "1",
                    env={"BLOCK_PROCESS": blocked, "DESCENDANT_PID": str(pid_file)},
                )
                self.assertEqual(result.returncode, 1, result.stderr)
                output = result.stdout + result.stderr
                self.assertIn("FAIL", output)
                self.assertIn("seed=73", output)
                self.assertIn("Failure trace:", output)
                traces = list(root.glob("simulations/run-*/**/*.log"))
                self.assertEqual(len(traces), 1)
                trace = traces[0].read_text()
                self.assertIn("command=", trace)
                self.assertIn("seed=73", trace)
                self.assertIn("blocked " + blocked, trace)
                self.assertIn("TIMEOUT after 1 host seconds; process group terminated", trace)
                pid = int(pid_file.read_text())
                status = Path(f"/proc/{pid}/status")
                deadline = time.monotonic() + 2
                while status.exists():
                    try:
                        state = next(line for line in status.read_text().splitlines()
                                     if line.startswith("State:")).split()[1]
                    except FileNotFoundError:
                        break
                    # An orphan may await reaping by the host init. A zombie
                    # has exited and cannot retain resources or run helpers.
                    if state in ["Z", "X"]:
                        break
                    if time.monotonic() >= deadline:
                        self.fail("descendant survived the host deadline")
                    time.sleep(0.01)
                if blocked == "case":
                    self.assertIn("--replay-bundle", output)
                    record = json.loads(next(root.glob("simulations/run-*/case-*/result.json")).read_text())
                    self.assertEqual(record["failure"], "timeout")

    def test_workers_coexist_in_distinct_processes_with_grouped_metrics(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            fifo = root / "rendezvous"
            os.mkfifo(fifo)
            result = self.run_fixture(root, "--jobs", "2", "--show-output", "--seed", "42",
                                      env={"RENDEZVOUS": str(fifo)})
            self.assertEqual(result.returncode, 0, result.stderr)
            lines = result.stdout.splitlines()
            metrics = [line for line in lines if line.startswith("[scoreboard]")]
            self.assertEqual(len(metrics), 2)
            self.assertNotEqual(metrics[0].split("pid=")[1], metrics[1].split("pid=")[1])
            for metric in metrics:
                name = metric.split("case=")[1].split()[0]
                following = lines[lines.index(metric) + 1:]
                next_result = next(line for line in following if line.startswith("[simulation-result]"))
                self.assertIn(f"PASS {name} seed=42", next_result)
            self.assertEqual(list(root.glob("simulations/run-*/**/*.log")), [])

    def test_failure_keeps_complete_stdout_stderr_and_nonzero_status(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            result = self.run_fixture(root, "--exact", "--filter", "tests::first", "--seed", "73",
                                      env={"FAIL_CASE": "tests::first"})
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("jobs=1", result.stdout)
            self.assertIn("FAIL tests::first seed=73", result.stdout)
            self.assertNotIn("full failure context", result.stdout)
            traces = list(root.glob("simulations/run-*/**/*.log"))
            self.assertEqual(len(traces), 1)
            trace = traces[0].read_text()
            self.assertIn("case=tests::first seed=73", trace)
            self.assertIn("stderr evidence", trace)
            self.assertEqual(trace.count("full failure context"), 100)


    def test_portable_bundle_replays_captured_inputs_settings_and_emitted_artifacts(self):
        import shutil

        with tempfile.TemporaryDirectory() as destination:
            fresh = Path(destination)
            with tempfile.TemporaryDirectory() as original:
                root = Path(original)
                history = root / "external.history"
                history.write_text("retained history input\n")
                env = {"PULSEBEAM_SIM_HISTORY": str(history), "EXPECT_HISTORY": history.read_text(),
                       "RUST_LOG": "off", "EXPECT_ARTIFACTS": "1", "PRIVATE_TOKEN": "never retain this",
                       "FAIL_CASE": "tests::first", "MUTATE_HISTORY": str(history)}
                result = self.run_fixture(root, "--filter", "tests::first", "--exact", "--seed", "73", "--history-search", "guided", env=env)
                self.assertEqual(result.returncode, 1, result.stderr)
                bundle = next(root.glob("simulations/run-*"))
                manifest = json.loads((bundle / "manifest.json").read_text())
                self.assertEqual(manifest["proof"]["inputs"]["simulator"], RUNNER.sha256(root / "libtest"))
                self.assertEqual(manifest["selection"]["from_seed"], 73)
                self.assertEqual(manifest["selection"]["history_search"], "guided")
                self.assertEqual(manifest["settings"], {"RUST_LOG": "off"})
                self.assertEqual(history.read_text(), "changed after capture")
                self.assertIn("outputs/scenario.json", manifest["cases"][0]["artifacts"])
                self.assertIn("outputs/scratch/nearby.history", manifest["cases"][0]["artifacts"])
                self.assertNotIn("never retain this", (bundle / "manifest.json").read_text())
                replay_command = manifest["cases"][0]["replay"]
                self.assertNotIn(str(bundle), replay_command)
                self.assertIn(f"After extraction: {replay_command}", result.stdout)
                shutil.move(str(bundle), fresh / "portable")
            # Resolve the command from the extracted bundle, not the original worker.
            command = replay_command.replace(
                '"${SIMULATION_BUNDLE_ROOT:?set to the extracted run directory}"',
                shlex.quote(str(fresh / "portable")),
            )
            args = shlex.split(command)
            self.assertEqual(args[:4], ["./bazel", "run", "//:replay", "--"])
            replay = self.run_fixture(fresh, *args[4:],
                                      env={"EXPECT_HISTORY": "retained history input\n", "RUST_LOG": "wrong",
                                           "EXPECT_ARTIFACTS": "1", "FAIL_CASE": "tests::first"})
            self.assertEqual(replay.returncode, 1, replay.stderr)
            new = next(fresh.glob("simulations/run-*"))
            record = json.loads((new / "manifest.json").read_text())["cases"][0]
            self.assertEqual(record["seed"], 73)
            self.assertEqual(json.loads((new / "manifest.json").read_text())["selection"]["history_search"], "guided")
            self.assertEqual(record["exit_status"], 7)
            self.assertIn("captured history=retained history input", (new / "case-0000/trace.log").read_text())
            binary = fresh / "libtest"
            original_bytes = binary.read_bytes()
            binary.write_bytes(original_bytes + b"\n# changed program\n")
            mismatch = self.run_fixture(fresh, "--replay-bundle", str(fresh / "portable"))
            self.assertEqual(mismatch.returncode, 1)
            self.assertIn("recorded runtime proof", mismatch.stderr)
            binary.write_bytes(original_bytes)
            (fresh / "portable/inputs/supplied.history").write_text("tampered")
            mismatch = self.run_fixture(fresh, "--replay-bundle", str(fresh / "portable"))
            self.assertEqual(mismatch.returncode, 1)
            self.assertIn("checksum mismatch", mismatch.stderr)

    def test_declared_helper_is_exercised_and_a_changed_helper_blocks_replay(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            helper = root / "incident-cli"
            helper.write_text("declared helper")
            result = self.run_fixture(root, "--incident-cli", str(helper),
                env={"PULSEBEAM_INCIDENT_CLI": "/ambient-helper", "EXPECT_INCIDENT_CLI": str(helper)})
            self.assertEqual(result.returncode, 0, result.stderr)
            bundle = next(root.glob("simulations/run-*"))
            proof = json.loads((bundle / "replay.json").read_text())["proof"]
            self.assertEqual(proof["inputs"]["incident_cli"], RUNNER.sha256(helper))
            helper.write_text("different helper")
            result = self.run_fixture(root, "--incident-cli", str(helper), "--replay-bundle", str(bundle))
            self.assertEqual(result.returncode, 1)
            self.assertIn("recorded runtime proof", result.stderr)
            rejected = next(path for path in root.glob("simulations/run-*") if path != bundle)
            self.assertEqual(json.loads((rejected / "manifest.json").read_text())["discovery"], [])

    def test_concrete_receipt_belongs_to_selected_process_and_input(self):
        for fault in ("WRONG_PROCESS", "WRONG_INPUT"):
            with self.subTest(fault=fault), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                history = root / "external.history"
                history.write_text("captured history")
                result = self.run_fixture(root, "--filter", "tests::first", "--exact", "--seed", "73",
                    env={"PULSEBEAM_SIM_HISTORY": str(history), "EXPECT_HISTORY": history.read_text(), fault: "1"})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("did not confirm concrete replay", result.stdout)

    def test_concrete_history_capture_and_emitted_reduction_replay_portably(self):
        import shutil

        with tempfile.TemporaryDirectory() as original, tempfile.TemporaryDirectory() as destination:
            root, fresh = Path(original), Path(destination)
            supplied = root / "external.history"
            supplied.write_text("supplied concrete history")
            result = self.run_fixture(root, "--filter", "tests::first", "--exact", "--seed", "73",
                env={"PULSEBEAM_SIM_HISTORY": str(supplied), "EXPECT_HISTORY": supplied.read_text(),
                     "MUTATE_HISTORY": str(supplied), "EMIT_HISTORY": "reduced concrete history", "FAIL_CASE": "tests::first"})
            self.assertEqual(result.returncode, 1, result.stderr)
            bundle = next(root.glob("simulations/run-*"))
            manifest = json.loads((bundle / "manifest.json").read_text())
            self.assertEqual((bundle / manifest["history"]["path"]).read_text(), "supplied concrete history")
            copied = fresh / "copied"
            shutil.copytree(bundle, copied)
            case = copied / "case-0000"
            replay = json.loads((case / "replay.json").read_text())
            self.assertEqual(replay["selection"]["from_seed"], 73)
            self.assertTrue(replay["selection"]["exact"])
            concrete = case / replay["history"]["path"]
            self.assertEqual(concrete.read_text(), "reduced concrete history")
            self.assertEqual((case / "outputs/claim.original.history").read_text(), "original history")
            for name, expected in [("claim.original.history", "original history"),
                                   ("claim.nearby.history", "nearby semantic variation"),
                                   ("claim.reduced.history", "reduced concrete history")]:
                self.assertEqual(manifest["cases"][0]["artifact_checksums"]["outputs/" + name],
                                 hashlib.sha256(expected.encode()).hexdigest())
            shutil.rmtree(root)
            result = self.run_fixture(fresh, "--replay-bundle", str(case),
                env={"PULSEBEAM_SIM_HISTORY": "/missing/ambient.history", "EXPECT_HISTORY": "reduced concrete history", "FAIL_CASE": "tests::first"})
            self.assertEqual(result.returncode, 1, result.stderr)
            replayed = next(fresh.glob("simulations/run-*/case-*/trace.log")).read_text()
            self.assertIn("captured history=reduced concrete history", replayed)
            self.assertNotIn("AssertionError", replayed)
            concrete.write_text("tampered")
            result = self.run_fixture(fresh, "--replay-bundle", str(case))
            self.assertEqual(result.returncode, 1)
            self.assertIn("history input checksum mismatch", result.stderr)

    def test_concrete_scenario_is_selected_and_runtime_bound_on_replay(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with self.assertRaisesRegex(ValueError, "unsupported property incident version"):
                RUNNER.property_owner(b'{"family":"tests::first","seed":73,"version":1}', "tests::first", 73)
            value = json.dumps({"version": 2, "family": "tests::first", "seed": 73,
                                "original": "two-viewer plan", "reduced": "one-viewer plan"})
            failure = {"FAIL_CASE": "tests::first"}
            result = self.run_fixture(root, "--exact", "--filter", "tests::first", "--seed", "73",
                                      env=failure | {"EMIT_SCENARIO": value})
            self.assertEqual(result.returncode, 1, result.stderr)
            case = next(root.glob("simulations/run-*/case-*"))
            first = json.loads((case / "replay.json").read_text())
            self.assertIsNone(first["history"])
            path = case / first["input"]["path"]
            self.assertEqual(path.read_text(), value)
            self.assertEqual(first["input"]["sha256"], hashlib.sha256(value.encode()).hexdigest())
            result = self.run_fixture(root, "--replay-bundle", str(case), "--show-output",
                                      env=failure | {"EXPECT_SCENARIO": value, RUNNER.PROPERTY_INPUT: "/missing/ambient"})
            self.assertEqual(result.returncode, 1, result.stderr)
            self.assertIn("reproduced original and reduced scenario", result.stdout)
            self.assertNotIn("simulation-infrastructure", result.stdout)
            ignored = self.run_fixture(root, "--replay-bundle", str(case))
            self.assertEqual(ignored.returncode, 1)
            self.assertIn("did not confirm concrete replay", ignored.stdout)
            raw = self.run_fixture(root, "--exact", "--filter", "tests::first", "--seed", "73",
                                   env={RUNNER.PROPERTY_INPUT: str(path)})
            self.assertEqual(raw.returncode, 1)
            self.assertIn("require --replay-bundle", raw.stderr)
            foreign = root / "foreign.json"
            foreign.write_text(value)
            for changed, message in [
                ({"selection": first["selection"] | {"exact": False}}, "one exact case"),
                ({"selection": first["selection"] | {"filter": "tests::second"}}, "recorded exact case"),
                ({"selection": first["selection"] | {"from_seed": 72}}, "recorded simulation seed"),
                ({"history": first["input"]}, "cannot consume both"),
                ({"settings": {RUNNER.PROPERTY_INPUT: str(path)}}, "unsupported replay settings"),
                ({"input": first["input"] | {"sha256": None}}, "checksum mismatch"),
                ({"input": first["input"] | {"path": os.path.relpath(foreign, case)}}, "inside the owning run"),
            ]:
                with self.subTest(changed=changed):
                    RUNNER.write_json(case / "replay.json", first | changed)
                    result = self.run_fixture(root, "--replay-bundle", str(case))
                    self.assertEqual(result.returncode, 1)
                    self.assertIn(message, result.stderr)
                    self.assertNotIn("[simulation-run]", result.stdout)
            RUNNER.write_json(case / "replay.json", first)
            with (root / "libtest").open("a") as binary:
                binary.write("\n# changed executable identity\n")
            result = self.run_fixture(root, "--replay-bundle", str(case))
            self.assertEqual(result.returncode, 1)
            self.assertIn("recorded runtime proof", result.stderr)

    def test_retention_errors_preserve_the_child_failure_and_complete_trace(self):
        for kind, message in [("ambiguous", "ambiguous concrete scenario"),
                              ("external-link", "inside owned outputs")]:
            with self.subTest(kind=kind), tempfile.TemporaryDirectory() as temp:
                root = Path(temp)
                external = root / "external"
                external.write_text("do not capture external bytes")
                env = {"FAIL_CASE": "tests::first", "EMIT_HISTORY": "reduced"}
                env.update({"EXTRA_REDUCTION": "1"} if kind == "ambiguous" else {"LINK_ARTIFACT": str(external)})
                result = self.run_fixture(root, "--exact", "--filter", "tests::first", env=env)
                self.assertEqual(result.returncode, 1, result.stderr)
                bundle = next(root.glob("simulations/run-*"))
                manifest = json.loads((bundle / "manifest.json").read_text())
                record = manifest["cases"][0]
                self.assertEqual(manifest["status"], "infrastructure")
                self.assertEqual(record["failure"], "exit")
                self.assertEqual(record["exit_status"], 7)
                self.assertIn(message, record["evidence_error"])
                self.assertNotIn("history", record)
                self.assertEqual((bundle / "case-0000/trace.log").read_text().count("full failure context"), 100)
                self.assertNotIn(external.read_text(), json.dumps(record))
                self.assertNotIn("replay", record)
                self.assertFalse((bundle / "case-0000/replay.json").exists())
                self.assertNotIn("After extraction:", result.stdout)

    def test_cli_rejects_incompatible_replay_before_discovery(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            result = self.run_fixture(root, "--exact", "--filter", "tests::first")
            self.assertEqual(result.returncode, 0, result.stderr)
            bundle = next(root.glob("simulations/run-*"))
            original = json.loads((bundle / "replay.json").read_text())
            for changes, message in [
                ({"version": 6}, "unsupported replay bundle version"),
                ({"replay_target": "//crates/pulsebeam-simulator:membership_replay"}, "recorded simulator owner"),
                ({"selection": original["selection"] | {"mode": "fast"}}, "unsupported replay selection"),
            ]:
                (bundle / "replay.json").write_text(json.dumps(original | changes))
                result = self.run_fixture(root, "--replay-bundle", str(bundle))
                self.assertEqual(result.returncode, 1, result.stderr)
                self.assertIn(message, result.stderr)
                artifact_root = next(line.split(" ", 1)[1] for line in result.stdout.splitlines()
                                     if line.startswith("[simulation-artifacts] "))
                manifest = json.loads((Path(artifact_root) / "manifest.json").read_text())
                self.assertEqual(manifest["status"], "infrastructure")
                self.assertEqual(manifest["discovery"], [])

    def test_provenance_input_and_evidence_errors_are_infrastructure_failures(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            result = self.run_fixture(root, "--incident-cli", str(root / "absent-helper"))
            self.assertEqual(result.returncode, 1)
            manifest = json.loads(next(root.glob("simulations/run-*/manifest.json")).read_text())
            self.assertEqual(manifest["status"], "infrastructure")
            self.assertIsNone(manifest["proof"])
            self.assertEqual(manifest["discovery"], [])
            result = self.run_fixture(root, env={"PULSEBEAM_SIM_REGRESSIONS": str(root / "absent")})
            self.assertEqual(result.returncode, 1)
            self.assertIn("simulation-infrastructure", result.stderr)
            (root / "not-directory").write_text("file")
            result = self.run_fixture(root, env={"TEST_UNDECLARED_OUTPUTS_DIR": str(root / "not-directory")})
            self.assertEqual(result.returncode, 1)
            self.assertIn("unable to create required evidence root", result.stderr)

    def test_discovery_and_launch_errors_keep_diagnostics(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            result = self.run_fixture(root, env={"FAIL_DISCOVERY": "1"})
            self.assertEqual(result.returncode, 1)
            bundle = next(root.glob("simulations/run-*"))
            self.assertEqual(json.loads((bundle / "manifest.json").read_text())["failure"], "discovery-exit")
            self.assertIn("discovery failure context", (bundle / "discovery-ignored.log").read_text())
            # Break the executable after preparing the same fixture.
            (root / "libtest").chmod(0o644)
            result = self.run_fixture(root)
            self.assertEqual(result.returncode, 1)
            manifests = [json.loads(path.read_text()) for path in root.glob("simulations/run-*/manifest.json")]
            self.assertIn("discovery-launch", [item.get("failure") for item in manifests])
            self.assertIn("Unable to start child", next(path for path in root.glob("simulations/run-*/discovery-ignored.log") if "Unable to start" in path.read_text()).read_text())
            (root / "libtest").chmod(0o755)
            result = self.run_fixture(root, "--exact", "--filter", "tests::first", env={"REMOVE_AFTER_DISCOVERY": "1"})
            self.assertEqual(result.returncode, 1)
            record = json.loads(next(root.glob("simulations/run-*/case-*/result.json")).read_text())
            self.assertEqual(record["failure"], "launch")
            self.assertIn("Unable to start child", next(root.glob("simulations/run-*/case-*/trace.log")).read_text())

    def test_explicit_standalone_destination_is_a_unique_owned_parent(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            parent = root / "retained"
            result = self.run_fixture(root, "--jobs", "1", "--artifacts-dir", str(parent), standalone=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            bundle = next(parent.glob("run-*"))
            self.assertIn(str(bundle), result.stdout)
            self.assertEqual(json.loads((bundle / "manifest.json").read_text())["status"], "passed")
            self.assertEqual(list(bundle.rglob("*.log")), [])

    def test_overlapping_invocations_have_disjoint_evidence(self):
        from concurrent.futures import ThreadPoolExecutor

        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.run_fixture(root)
            with ThreadPoolExecutor(max_workers=2) as executor:
                results = list(executor.map(lambda seed: self.run_fixture(root, "--seed", str(seed),
                                      env={"FAIL_CASE": "tests::first"}), [11, 22]))
            self.assertEqual([result.returncode for result in results], [1, 1])
            manifests = [json.loads(path.read_text()) for path in root.glob("simulations/run-*/manifest.json")]
            self.assertEqual(len(manifests), 3)
            failures = [item for item in manifests if item["status"] == "failed"]
            self.assertEqual({item["cases"][0]["seed"] for item in failures}, {11, 22})
            for trace in root.glob("simulations/run-*/case-*/trace.log"):
                self.assertEqual(trace.read_text().count("full failure context"), 100)


if __name__ == "__main__":
    unittest.main()
