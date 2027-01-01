"""Synthetic contract controls only. These bundles cannot close cost_close."""

from contextlib import redirect_stderr
from copy import deepcopy
import gzip
import hashlib
import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from uuid import UUID
from zipfile import ZipFile, ZipInfo

from proof_receipt import ReceiptError
from qa_cost import MAX_PROOF_KIB, PHASES, RUST_EDIT_FLAG, RUST_EDIT_OPTION, check_cost, compare, read_side, validate_scope
from qa_evidence import ZIP_OUTPUT, main

OLD, NEW = "1" * 40, "2" * 40
FAST, PROOF = "//pkg:fast/nested", "//pkg:proof"
CONFIGURATION = "a" * 64
SOLVER, CONTROL = "proof-resources/solver.json", "proof-resources/control.json"
HOST = {"id": "fixture", "os": "Linux", "arch": "x86_64", "cpu": "fixture", "kernel": "fixture",
        "logical_cpus": 8, "memory_bytes": 24 * 1024**3}


def event(kind, value, identifier=None, **fields):
    return {"id": {kind: identifier or {}}, kind: value, **fields}


def json_file(path, value):
    path.write_text(json.dumps(value))


def time_file(wall, rss=16384):
    return f"elapsed_seconds={wall}\npeak_rss_kib={rss}\nexit_status=0\n".encode()


def archive_bytes(entries):
    stream = io.BytesIO()
    with ZipFile(stream, "w") as archive:
        for name, raw in entries:
            archive.writestr(ZipInfo(name), raw)
    return stream.getvalue()


class CostContract(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.directory = Path(temporary.name).resolve()
        self.bundle = self.directory / "bundle"
        self.bundle.mkdir()
        self.scope_path = self.directory / "scope.json"
        self.count = 0
        self.scope = {"schema": 1, "candidate": NEW, "host": HOST, "jobs": 8, "test_jobs": 4, "bazel_version": "9.3.0",
                      "workloads": {"edit_to_fast": {"baseline": self.spec("//:fast", FAST),
                                                    "candidate": self.spec("//:fast", FAST)},
                                    "formal": {"baseline": {"not_present": "original checkout had no formal suite"},
                                               "candidate": self.spec("//:formal", PROOF)}}}
        self.provenance = {"commit": OLD, "source": "independent claims pin", "before_change_ms": 500,
                           "mode": "retrospective", "missing_before_image": "no retained before-image"}
        self.scope["workloads"]["edit_to_fast"]["baseline"]["provenance"] = self.provenance
        self.index = {"schema": 1, "evidence_class": "fixture", "workloads": {}}
        for name, pair in self.scope["workloads"].items():
            self.index["workloads"][name] = {}
            for side, spec in pair.items():
                if "not_present" in spec:
                    phases = None
                else:
                    wall = 600 if name == "formal" else 5 if side == "baseline" else 4
                    phases = self.make_side(side, spec, wall)
                self.index["workloads"][name][side] = phases

    def spec(self, suite, owner):
        spec = {"selection": [suite], "suite": True, "owners": [owner], "coverage": {},
                "invalidation_crate": "//pkg:edited", "preparation": {phase: f"fixture-{phase}" for phase in PHASES}}
        if owner == PROOF:
            spec["proofs"] = {owner: {"solver": 0, "control": 1}}
        else:
            spec["coverage"]["original-cases"] = {"owner": owner, "output": "test.log", "pattern": r"^cases=([0-9]+)$", "minimum": 1}
        return spec

    def make_side(self, side, spec, wall):
        phases = {phase: [] for phase in PHASES}
        for phase in ("cold", "warm", "warm", "warm", "cache_hit", "invalidation"):
            phases[phase].append(self.make_sample(side, spec, phase, wall if phase == "warm" else 20))
        return phases

    def make_sample(self, side, spec, phase, wall):
        self.count += 1
        start = self.count * 2_000_000
        finish = start + wall * 1000
        invocation = str(UUID(int=self.count))
        commit = OLD if side == "baseline" else NEW
        workspace = f"/recorded/workspaces/{side}"
        base = f"/recorded/output/{side}/{'cold-' + invocation if phase == 'cold' else 'warm'}"
        label, = spec["owners"]
        log_dir = f"file://{base}/execroot/_main/bazel-out/k8-fastbuild/testlogs/{label[2:].replace(':', '/')}"
        conf = {"id": CONFIGURATION}
        identifier = {"label": label, "configuration": conf}
        attempt = {**identifier, "run": 1, "shard": 1, "attempt": 1}
        cached = phase == "cache_hit"
        attempt_start = start - (2_000_000 if cached else 0) + 100
        output_paths = {"test.log": "test.log", "test.xml": "test.xml"}
        if "proofs" in spec:
            output_paths[ZIP_OUTPUT] = "test.outputs/outputs.zip"
        targets = [spec["selection"][0]] if spec["suite"] else spec["selection"]
        expansion = {"testSuiteExpansions": [{"suiteLabel": targets[0], "testLabels": [label]}]} if spec["suite"] else {}
        edit = f", {spec['invalidation_crate']}@{RUST_EDIT_FLAG}" if phase == "invalidation" else ""
        starlark = [{"optionName": RUST_EDIT_OPTION, "optionValue": f"[//@-Dwarnings{edit}]"}]
        events = [
            event("started", {"uuid": invocation, "command": "test", "buildToolVersion": "9.3.0",
                              "workspaceDirectory": workspace, "workingDirectory": workspace, "startTimeMillis": start}),
            event("optionsParsed", {"startupOptions": ["--output_base=" + base],
                                    "cmdLine": ["--config=local", "--jobs=8", "--local_test_jobs=4", "--remote_cache=",
                                                "--remote_executor=", "--workspace_status_command=tools/simulation-status.sh",
                                                f"--cache_test_results={int(phase in {'cache_hit', 'invalidation'})}",
                                                f"--build_event_json_file=/capture/{invocation}.jsonl",
                                                f"--profile=/capture/{invocation}.profile.gz"]}),
            event("structuredCommandLine", {"sections": [{"sectionLabel": "command options",
                                                         "optionList": {"option": starlark}}]},
                  {"commandLineLabel": "canonical"}),
            event("workspaceStatus", {"item": [{"key": key, "value": value} for key, value in {
                "STABLE_SIM_REVISION": commit, "STABLE_SIM_DIRTY": "false",
                "STABLE_SIM_FINGERPRINT": hashlib.sha256((commit + "\0").encode()).hexdigest(),
            }.items()]}),
            {"id": {"pattern": {"pattern": targets}}, "expanded": expansion,
             "children": [{"targetConfigured": {"label": label}}]},
            event("configuration", {"mnemonic": "k8-fastbuild"}, conf),
            {"id": {"targetConfigured": {"label": label}}, "configured": {"testSize": "SMALL"},
             "children": [{"targetCompleted": identifier}]},
            {"id": {"targetCompleted": identifier}, "completed": {"success": True},
             "children": [{"testResult": attempt}, {"testSummary": identifier}]},
            event("testResult", {"status": "PASSED", "cachedLocally": cached,
                                 "testAttemptStartMillisEpoch": attempt_start,
                                 "testAttemptDurationMillis": 2000,
                                 "executionInfo": {"strategy": "linux-sandbox"},
                                 "testActionOutput": [{"name": name, "uri": f"{log_dir}/{path}"}
                                                      for name, path in output_paths.items()]}, attempt),
            event("testSummary", {"overallStatus": "PASSED", "totalRunCount": 1, "totalNumCached": int(cached),
                                  "passed": [{"uri": log_dir + "/test.log"}]}, identifier),
            {"id": {"buildFinished": {}}, "finished": {"exitCode": {"name": "SUCCESS"}, "overallSuccess": True,
                                                      "finishTimeMillis": finish}, "lastMessage": True},
        ]
        directory = self.bundle / invocation
        directory.mkdir()
        identity = {"commit": commit, "dirty": False}
        manifest = {"invocation": invocation, "host": HOST, "phase": phase,
                    "preparation": spec["preparation"][phase], "start_ms": start, "finish_ms": finish,
                    "checkout_before": identity, "checkout_after": identity, "files": {},
                    "outputs": {label: {name: name for name in output_paths}}}
        metadata = json.dumps({"bazel_version": "release 9.3.0", "build_id": invocation, "output_base": base,
                               "profile_start_ts": start})
        trace = []
        if phase == "invalidation":
            trace = [
                {"cat": "general information", "name": "subprocess.run", "tid": 7, "ts": 10, "dur": 30},
                {"cat": "action processing", "name": "Compiling Rust bin edited (2 files)", "tid": 7,
                 "args": {"mnemonic": "Rustc"}, "ts": 8, "dur": 40},
            ]
        if "proofs" in spec and not cached:
            trace.append({"cat": "action processing", "name": f"Testing {label}", "ph": "X", "tid": 8,
                          "args": {"mnemonic": "TestRunner"}, "ts": 100_000, "dur": 2_100_000})
        lines = ",\n".join(json.dumps(entry) for entry in trace)
        profile = gzip.compress(f'{{"otherData":{metadata},"traceEvents":[\n{lines}\n ]\n}}'.encode())
        raw = {"time.txt": time_file(wall), "bep.jsonl": self.encode(events), "profile.gz": profile, "test.log": b"cases=10\n",
               "test.xml": b'<testsuites><testsuite name="fixture"><testcase name="checked"/></testsuite></testsuites>\n'}
        if "proofs" in spec:
            solver = {"start_ms": attempt_start + 100, "finish_ms": attempt_start + 1100,
                      "elapsed_us": 1_000_000, "peak_rss_kib": MAX_PROOF_KIB, "exit_status": 0}
            control = {**solver, "start_ms": attempt_start + 1200, "finish_ms": attempt_start + 1700,
                       "elapsed_us": 500_000, "peak_rss_kib": 16384, "exit_status": 1}
            raw[ZIP_OUTPUT] = archive_bytes([(SOLVER, json.dumps(solver)), (CONTROL, json.dumps(control)),
                                            ("proof_receipt.json", "{}")])
        for name, contents in raw.items():
            (directory / name).write_bytes(contents)
            manifest["files"][name] = hashlib.sha256(contents).hexdigest()
        json_file(directory / "sample.json", manifest)
        return invocation

    @staticmethod
    def encode(events):
        return "".join(json.dumps(item) + "\n" for item in events).encode()

    def run_fixture(self):
        json_file(self.bundle / "index.json", self.index)
        validate_scope(self.scope)
        return compare(self.bundle, self.scope, "fixture")

    def sample(self, side="candidate", name="edit_to_fast", phase="warm", n=0):
        return self.bundle / self.index["workloads"][name][side][phase][n]

    def update_sample(self, sample, update):
        path = sample / "sample.json"
        raw = json.loads(path.read_bytes())
        update(raw)
        json_file(path, raw)

    def update_file(self, sample, name, raw):
        (sample / name).write_bytes(raw)
        self.update_sample(sample, lambda item: item["files"].update({name: hashlib.sha256(raw).hexdigest()}))

    def update_event(self, sample, kind, update):
        events = [json.loads(line) for line in (sample / "bep.jsonl").read_bytes().splitlines()]
        item, = [item for item in events if kind in item["id"]]
        update(item)
        self.update_file(sample, "bep.jsonl", self.encode(events))

    def proof_entries(self, sample):
        with ZipFile(sample / ZIP_OUTPUT) as archive:
            return [(entry.filename, archive.read(entry)) for entry in archive.infolist()]

    def update_proof(self, sample, member, **values):
        self.update_file(sample, ZIP_OUTPUT, archive_bytes([
            (name, json.dumps({**json.loads(raw), **values}) if name == member else raw)
            for name, raw in self.proof_entries(sample)
        ]))

    def test_fixture_comparison_and_budget_edges(self):
        report = self.run_fixture()["workloads"]
        self.assertEqual(report["edit_to_fast"]["warm_median_seconds"], {"baseline": 5, "candidate": 4})
        self.assertEqual(report["edit_to_fast"]["baseline_provenance"], self.provenance)
        self.assertEqual(report["formal"]["added_median_seconds"], 600)
        formal = report["formal"]["runs"]["candidate"]
        for phase in ("warm", "cold", "invalidation"):
            self.assertEqual(formal[phase][0]["proof_rss_kib"], {PROOF: {"solver": MAX_PROOF_KIB, "control": 16384}})
        self.assertEqual(formal["cache_hit"][0]["tests"][0]["mode"], "cached-local")
        self.assertEqual(formal["cache_hit"][0]["proof_rss_kib"], {})
        self.assertEqual(set(report["edit_to_fast"]["runs"]["candidate"]), set(PHASES))

    def test_production_dispatch_rejects_fixtures_and_requires_separate_scope(self):
        self.run_fixture()
        json_file(self.scope_path, self.scope)
        with patch("qa_cost.git", side_effect=[str(self.directory), NEW, "", OLD]):
            with self.assertRaisesRegex(ReceiptError, "fixture evidence is not acceptance"):
                check_cost(self.bundle, self.scope_path, self.directory)
        json_file(self.bundle / "scope.json", self.scope)
        with self.assertRaisesRegex(ReceiptError, "scope must be supplied separately"):
            check_cost(self.bundle, self.bundle / "scope.json", self.directory)
        output = io.StringIO()
        with patch.dict("os.environ", {"PB_QA_COST_SCOPE": ""}), patch("sys.argv", ["qa_evidence", "--stage=cost",
                        "--artifacts", str(self.bundle)]), redirect_stderr(output):
            self.assertEqual(main(), 1)
        self.assertIn("independently pinned scope", output.getvalue())

    def test_real_checkout_must_match_pin_and_be_clean(self):
        json_file(self.scope_path, self.scope)
        for result, expected in (([str(self.directory), OLD], "HEAD differs"),
                                 ([str(self.directory), NEW, "?? new"], "checkout is dirty")):
            with self.subTest(expected=expected), patch("qa_cost.git", side_effect=result):
                with self.assertRaisesRegex(ReceiptError, expected):
                    check_cost(self.bundle, self.scope_path, self.directory)

    def test_missing_baseline_or_candidate_or_original_workload(self):
        intact = deepcopy(self.index)
        for name in ("baseline", "candidate"):
            self.index["workloads"]["edit_to_fast"].pop(name)
            with self.assertRaisesRegex(ReceiptError, "evidence sides"):
                self.run_fixture()
            self.index = deepcopy(intact)
        self.index["workloads"].pop("edit_to_fast")
        with self.assertRaisesRegex(ReceiptError, "independently pinned cost workloads"):
            self.run_fixture()

    def test_scope_pins_owners_independently(self):
        self.scope["workloads"]["edit_to_fast"]["candidate"]["owners"].append("//pkg:original-owner")
        with self.assertRaisesRegex(ReceiptError, "independently pinned cost owners"):
            self.run_fixture()

    def test_warm_samples_are_distinct_and_at_least_three(self):
        warm = self.index["workloads"]["edit_to_fast"]["candidate"]["warm"]
        warm[2] = warm[0]
        with self.assertRaisesRegex(ReceiptError, "reused cost invocation"):
            self.run_fixture()
        warm.pop()
        with self.assertRaisesRegex(ReceiptError, "at least three"):
            self.run_fixture()

    def test_retrospective_provenance_requires_collection_after_boundary(self):
        self.provenance["before_change_ms"] = 100_000_000
        with self.assertRaisesRegex(ReceiptError, "contradicts retrospective provenance"):
            self.run_fixture()
        self.provenance["mode"] = "before-image"
        self.run_fixture()

    def test_dirty_bep_and_wrong_observed_checkout(self):
        sample = self.sample(side="baseline")
        self.update_event(sample, "workspaceStatus", lambda item: item["workspaceStatus"]["item"][1].update(value="true"))
        with self.assertRaisesRegex(ReceiptError, "clean pinned baseline"):
            self.run_fixture()
        self.update_sample(sample, lambda item: item["checkout_after"].update(commit=NEW))
        with self.assertRaisesRegex(ReceiptError, "wrong or dirty checkout observation"):
            self.run_fixture()

    def test_cost_requires_the_full_owner_workload(self):
        for bep in self.bundle.glob("*/bep.jsonl"):
            self.update_event(bep.parent, "optionsParsed",
                              lambda item: item["optionsParsed"]["cmdLine"].append("--test_arg=smaller"))
        with self.assertRaisesRegex(ReceiptError, "--test_arg"):
            self.run_fixture()

    def test_host_and_jobs_and_config_mismatch(self):
        sample = self.sample()
        for flag, profile, expected in ((1, "--jobs=9", "cost option: jobs"), (0, "--config=dev", "cost option: config")):
            old = (sample / "bep.jsonl").read_bytes()
            self.update_event(sample, "optionsParsed", lambda item: item["optionsParsed"]["cmdLine"].__setitem__(flag, profile))
            with self.assertRaisesRegex(ReceiptError, expected):
                self.run_fixture()
            self.update_file(sample, "bep.jsonl", old)
        self.update_sample(sample, lambda item: item["host"].update(id="other"))
        with self.assertRaisesRegex(ReceiptError, "sample host mismatch"):
            self.run_fixture()

    def test_truncated_bep_and_xml_and_missing_log(self):
        sample = self.sample()
        old = (sample / "bep.jsonl").read_bytes()
        self.update_file(sample, "bep.jsonl", b"\n".join(old.splitlines()[:-1]) + b"\n")
        with self.assertRaisesRegex(ReceiptError, "missing BEP lastMessage"):
            self.run_fixture()
        self.update_file(sample, "bep.jsonl", old)
        self.update_file(sample, "test.xml", b"<testsuite>")
        with self.assertRaisesRegex(ValueError, "truncated or malformed test XML"):
            self.run_fixture()
        (sample / "test.log").unlink()
        with self.assertRaisesRegex(ReceiptError, "missing, empty or aliased cost artifact"):
            self.run_fixture()

    def test_nested_target_log_uri_must_match_all_label_segments(self):
        sample = self.sample()

        bep = (sample / "bep.jsonl").read_bytes().replace(b"/fast/nested/", b"/impostor/nested/")
        self.update_file(sample, "bep.jsonl", bep)
        with self.assertRaisesRegex(ReceiptError, "wrong test log URI"):
            self.run_fixture()

    def test_retained_verbose_gnu_time_and_wrong_same_run_profile(self):
        sample = self.sample()
        self.update_file(sample, "time.txt", b'\tCommand being timed: "./bazel test"\n'
                         b"\tElapsed (wall clock) time (h:mm:ss or m:ss): 0:04.00\n"
                         b"\tMaximum resident set size (kbytes): 16384\n\tExit status: 0\n")
        self.run_fixture()
        self.update_file(sample, "profile.gz", (self.sample(n=1) / "profile.gz").read_bytes())
        with self.assertRaisesRegex(ReceiptError, "wrong Bazel profile invocation identity"):
            self.run_fixture()

    def test_cached_warm_and_stale_cache_hit(self):
        hit = self.sample(phase="cache_hit")
        bep = (hit / "bep.jsonl").read_bytes().replace(CONFIGURATION.encode(), b"b" * 64)
        self.update_file(hit, "bep.jsonl", bep)
        self.run_fixture()
        self.update_file(hit, "test.log", b"cases=12\n")
        with self.assertRaisesRegex(ReceiptError, "do not identify the latest warm outputs"):
            self.run_fixture()
        warm = self.sample()
        self.update_event(warm, "testResult", lambda item: item["testResult"].update(cachedLocally=True))
        self.update_event(warm, "testSummary", lambda item: item["testSummary"].update(totalNumCached=1))
        with self.assertRaisesRegex(ReceiptError, "fresh local test result"):
            self.run_fixture()

    def test_coverage_is_parsed_from_retained_output_and_cannot_regress(self):
        self.update_file(self.sample(), "test.log", b"cases=9\n")
        with self.assertRaisesRegex(ReceiptError, "lower reached coverage"):
            self.run_fixture()
        self.update_file(self.sample(), "test.log", b"no reached work\n")
        with self.assertRaisesRegex(ReceiptError, "missing/ambiguous coverage"):
            self.run_fixture()

    def set_wall(self, sample, seconds):
        self.update_file(sample, "time.txt", time_file(seconds))
        self.update_sample(sample, lambda item: item.update(finish_ms=item["start_ms"] + seconds * 1000))

    def test_median_edit_to_fast_cannot_slow_down(self):
        for n in (0, 1):
            self.set_wall(self.sample(n=n), 6)
        with self.assertRaisesRegex(ReceiptError, "slower median edit-to-fast"):
            self.run_fixture()

    def test_configuration_edit_must_match_pin_and_phase(self):
        self.update_event(self.sample(phase="invalidation"), "structuredCommandLine",
                          lambda item: item["structuredCommandLine"]["sections"][0]["optionList"]["option"][0].update(
                              optionValue="[//@-Dwarnings]"))
        with self.assertRaisesRegex(ReceiptError, "missing or unexpected Rust configuration edit"):
            self.run_fixture()
        self.scope["workloads"]["edit_to_fast"]["candidate"]["invalidation_crate"] = "//pkg:other"
        with self.assertRaisesRegex(ReceiptError, "must use the same Rust configuration edit"):
            self.run_fixture()

    def test_warm_run_requires_the_workspace_warning_policy(self):
        self.update_event(self.sample(), "structuredCommandLine",
                          lambda item: item["structuredCommandLine"]["sections"][0]["optionList"]["option"].clear())
        with self.assertRaisesRegex(ReceiptError, "missing or unexpected Rust configuration edit"):
            self.run_fixture()

    def test_invalidation_requires_an_executed_rustc_not_just_a_disk_cache_transfer(self):
        sample = self.sample(phase="invalidation")
        profile = gzip.decompress((sample / "profile.gz").read_bytes())
        self.update_file(sample, "profile.gz", gzip.compress(profile.replace(b'"subprocess.run"', b'"disk cache"')))
        with self.assertRaisesRegex(ReceiptError, "missing local Rustc subprocess in edit profile"):
            self.run_fixture()

    def test_unaffected_cache_attempt_survives_global_configuration_change(self):
        spec = {**self.scope["workloads"]["edit_to_fast"]["candidate"], "invalidation_owners": []}
        phases = self.index["workloads"]["edit_to_fast"]["candidate"]
        edit = self.sample(phase="invalidation")
        attempt = json.loads((self.sample(n=2) / "sample.json").read_bytes())["start_ms"] + 100
        self.update_event(edit, "testResult", lambda item: item["testResult"].update(
            cachedLocally=True, testAttemptStartMillisEpoch=attempt))
        self.update_event(edit, "testSummary", lambda item: item["testSummary"].update(totalNumCached=1))
        bep = (edit / "bep.jsonl").read_bytes().replace(CONFIGURATION.encode(), b"b" * 64)
        self.update_file(edit, "bep.jsonl", bep)
        read_side(self.bundle, phases, self.scope, "candidate", spec, set())
        self.update_file(edit, "test.log", b"cases=11\n")
        with self.assertRaisesRegex(ReceiptError, "cache evidence changed outside invalidation scope"):
            read_side(self.bundle, phases, self.scope, "candidate", spec, set())
        self.update_file(edit, "test.log", b"cases=10\n")
        self.update_event(edit, "testResult", lambda item: item["testResult"].update(
            testAttemptStartMillisEpoch=attempt - 1))
        with self.assertRaisesRegex(ReceiptError, "cache evidence changed outside invalidation scope"):
            read_side(self.bundle, phases, self.scope, "candidate", spec, set())

    def test_edit_to_fast_after_invalidation_cannot_slow_down(self):
        self.set_wall(self.sample(phase="invalidation"), 21)
        with self.assertRaisesRegex(ReceiptError, "slower edit-to-fast after invalidation"):
            self.run_fixture()

    def test_new_obligation_can_be_measured_separately(self):
        spec = self.spec("//:new-check", "//tools:new_test")
        self.scope["workloads"]["new-check"] = {
            "baseline": {"not_present": "independently reviewed new obligation"}, "candidate": spec,
        }
        self.index["workloads"]["new-check"] = {"baseline": None, "candidate": self.make_side("candidate", spec, 3)}
        report = self.run_fixture()["workloads"]["new-check"]
        self.assertTrue(report["incremental_workload"])
        self.assertEqual(report["added_median_seconds"], 3)
        self.index["workloads"]["new-check"]["baseline"] = {}
        with self.assertRaisesRegex(ReceiptError, "unexpected measurement"):
            self.run_fixture()

    def test_formal_median_is_reported_without_a_time_ceiling(self):
        for n in (0, 1):
            self.set_wall(self.sample(name="formal", n=n), 900)
        formal = self.run_fixture()["workloads"]["formal"]
        self.assertEqual(formal["added_median_seconds"], 900)

    def test_formal_per_proof_rss_ceiling(self):
        self.update_proof(self.sample(name="formal"), SOLVER, peak_rss_kib=MAX_PROOF_KIB + 1)
        with self.assertRaisesRegex(ReceiptError, "per-proof RSS exceeds 4 GiB"):
            self.run_fixture()

    def test_formal_scope_pins_role_exit_statuses(self):
        proofs = self.scope["workloads"]["formal"]["candidate"]["proofs"]
        for invalid in (["solver", "control"], {"solver": False}, {"nested/solver": 0}):
            with self.subTest(invalid=invalid):
                proofs[PROOF] = invalid
                with self.assertRaisesRegex(ReceiptError, "invalid formal proof process roster or exit status"):
                    self.run_fixture()
        proofs[PROOF] = {"solver": 0, "control": 1, "extra": 0}
        with self.assertRaisesRegex(ReceiptError, "proof processes: missing.*extra"):
            self.run_fixture()

    def test_formal_archive_rejects_unpinned_and_duplicate_members(self):
        sample = self.sample(name="formal")
        entries = self.proof_entries(sample)
        self.update_file(sample, ZIP_OUTPUT, archive_bytes(entries + [("proof-resources/nested/extra.json", "{}")]))
        with self.assertRaisesRegex(ReceiptError, "proof processes:.*unexpected.*nested/extra.json"):
            self.run_fixture()
        with self.assertWarns(UserWarning):
            raw = archive_bytes(entries + [entries[0]])
        self.update_file(sample, ZIP_OUTPUT, raw)
        with self.assertRaisesRegex(ReceiptError, "duplicate archive members"):
            self.run_fixture()

    def test_formal_validates_pinned_negative_control_exit_and_exact_record(self):
        sample = self.sample(name="formal")
        original = (sample / ZIP_OUTPUT).read_bytes()
        for fields, reason in (({"exit_status": 0}, "wrong proof exit status"),
                               ({"exit_status": True}, "proof resources must be integers"),
                               ({"elapsed_us": 500000.0}, "proof resources must be integers"),
                               ({"units": "KiB"}, "proof resource fields"),
                               ({"elapsed_us": 1_500_001}, "proof elapsed time disagrees")):
            with self.subTest(fields=fields):
                self.update_proof(sample, CONTROL, **fields)
                with self.assertRaisesRegex(ReceiptError, reason):
                    self.run_fixture()
                self.update_file(sample, ZIP_OUTPUT, original)
        self.update_proof(sample, CONTROL, elapsed_us=1_500_000)
        self.run_fixture()
        self.update_file(sample, ZIP_OUTPUT, archive_bytes([
            (name, raw[:-1] + b', "exit_status": 1}' if name == CONTROL else raw)
            for name, raw in self.proof_entries(sample)
        ]))
        with self.assertRaisesRegex(ReceiptError, "duplicate JSON key: exit_status"):
            self.run_fixture()

    def test_formal_requires_the_bep_outputs_zip_not_detached_timing(self):
        sample = self.sample(name="formal")
        self.update_sample(sample, lambda item: item["outputs"][PROOF].pop(ZIP_OUTPUT))
        with self.assertRaisesRegex(ReceiptError, "missing retained BEP proof outputs ZIP"):
            self.run_fixture()
        self.update_sample(sample, lambda item: item["outputs"][PROOF].update({ZIP_OUTPUT: ZIP_OUTPUT}))
        self.update_event(sample, "testResult", lambda item: item["testResult"].update(testActionOutput=[
            output for output in item["testResult"]["testActionOutput"] if output["name"] != ZIP_OUTPUT
        ]))
        with self.assertRaisesRegex(ReceiptError, "missing retained BEP proof outputs ZIP"):
            self.run_fixture()
        self.update_sample(sample, lambda item: item.update(proof_times={PROOF: {"solver": {"time": "solver.time"}}}))
        with self.assertRaisesRegex(ReceiptError, r"detached sample\.proof_times"):
            self.run_fixture()

    def test_formal_rejects_substituted_zip(self):
        sample = self.sample(name="formal")
        other = self.sample(name="formal", n=1)
        self.update_file(sample, ZIP_OUTPUT, (other / ZIP_OUTPUT).read_bytes())
        with self.assertRaisesRegex(ReceiptError, "proof timing is outside its TestRunner action"):
            self.run_fixture()

        def substitute_uri(item):
            output, = [entry for entry in item["testResult"]["testActionOutput"] if entry["name"] == ZIP_OUTPUT]
            output["uri"] = output["uri"].replace("test.outputs/outputs.zip", "substitute.zip")

        self.update_event(sample, "testResult", substitute_uri)
        with self.assertRaisesRegex(ReceiptError, "wrong proof outputs ZIP URI"):
            self.run_fixture()

    def test_formal_uses_profile_action_end_not_bep_duration(self):
        sample = self.sample(name="formal", phase="cold")
        self.update_event(sample, "testResult", lambda item: item["testResult"].update(testAttemptDurationMillis="1500"))
        self.run_fixture()
        profile = gzip.decompress((sample / "profile.gz").read_bytes())
        self.update_file(sample, "profile.gz", gzip.compress(profile.replace(b'"dur": 2100000', b'"dur": 1600000')))
        with self.assertRaisesRegex(ReceiptError, "proof timing is outside its TestRunner action"):
            self.run_fixture()
        self.update_file(sample, "profile.gz", gzip.compress(profile.replace(b'Testing ' + PROOF.encode(), b'Testing //other:proof')))
        with self.assertRaisesRegex(ReceiptError, "missing TestRunner profile action"):
            self.run_fixture()

    def test_formal_cached_evidence_must_match_verified_original_attempt(self):
        hit = self.sample(name="formal", phase="cache_hit")
        original = (hit / ZIP_OUTPUT).read_bytes()
        self.update_file(hit, ZIP_OUTPUT, archive_bytes([(name, raw) for name, raw in self.proof_entries(hit)
                                                        if name != CONTROL]))
        with self.assertRaisesRegex(ReceiptError, "cache-hit artifacts do not identify"):
            self.run_fixture()
        self.update_file(hit, ZIP_OUTPUT, original)
        self.update_event(hit, "testResult", lambda item: item["testResult"].update(testAttemptDurationMillis="900"))
        with self.assertRaisesRegex(ReceiptError, "cache-hit artifacts do not identify"):
            self.run_fixture()


if __name__ == "__main__":
    unittest.main()
