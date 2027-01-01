"""Positive and fail-closed controls for the CI and regional evidence checks."""

from contextlib import redirect_stdout
from copy import deepcopy
import hashlib
from io import StringIO
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
from warnings import catch_warnings, simplefilter
from zipfile import ZipFile

from proof_receipt import ReceiptError, candidate_sha256, proof_identity
from qa_evidence import (CATALOG_OWNER, CATALOG_WIRE, CONFIG, DIRECTED_REPLAY_OWNER, MISSING_CLAIM_OWNER,
                         MEDIA_LINT, MEDIA_SUITE, MISSING_CLAIM_TOKEN, PROOF_OUTPUT, REGIONAL_OWNERS,
                         SIM_PACKAGE, REGIONAL_SIMULATIONS, REGIONAL_SUITE, SIM_MANIFEST,
                         SUITE, ZIP_OUTPUT, MissingMediaClaim, Proof, check, check_media, check_regional, main,
                         ci_witnesses, media_matches, media_missing_claim_control, read_proof, read_witness, sha256)


NATIVELINK_ENDPOINT = "grpcs://127.0.0.1:50051"
CANDIDATE = "c" * 40
INVOCATION = "15ac9d46-b57b-47fc-820d-7a379179c9a7"
CONFIG_ID = "a" * 64
PROOF = "//proof:case"
WITNESS = "//simulation:case"
BROWSER = "//browser:case"
ORDINARY = "//ordinary:case"
PROOFS = {PROOF: Proof("kani", ("proof/input.rs",), ("unwind=1",), {"kani": "pinned"}, ("lemma",))}
WITNESSES = {WITNESS: ("simulation", (r"witness\.json",)), BROWSER: ("browser", ())}


def event(kind, payload, *, identifier=None, field=None, children=()):
    return {"id": {kind: identifier or {}}, (field or kind): payload, "children": list(children)}


def simulation_case(name, seed=None):
    return {"case": name, "seed": seed, "seed_selection": "authored-default" if seed is None else "explicit",
            "status": "passed", "failure": None, "exit_status": 0}


def simulation_manifest(runner, cases, *, helper=True, binary="b"):
    inputs = {"runner": sha256(runner), "simulator": binary * 64, "python": "a" * 64}
    if helper:
        inputs["incident_cli"] = "c" * 64
    replay = "//:replay"
    digest = hashlib.sha256(json.dumps({"owner": replay, "inputs": inputs}, sort_keys=True).encode()).hexdigest()
    return {"version": 7, "status": "passed", "replay_target": replay, "proof": {"inputs": inputs, "sha256": digest},
            "history": None, "input": None, "settings": {}, "cases": cases,
            "selection": {"from_seed": cases[0]["seed"], "seeds": 1, "history_search": "off",
                          "run_skipped": False, "filter": cases[0]["case"], "exact": True}}


class EvidenceFixture(unittest.TestCase):
    def setUp(self):
        temp = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(temp).resolve()
        self.bep = self.root / "test.bep.jsonl"

    def invocation(self, suite, labels, options, *, metadata=(), caches=None):
        caches = caches or {}
        self.events = [
            event("started", {"uuid": INVOCATION, "command": "test", "workspaceDirectory": str(self.root),
                              "startTimeMillis": "100"}),
            *metadata,
            event("optionsParsed", {"cmdLine": options}),
            event("pattern", {"testSuiteExpansions": [{"suiteLabel": suite, "testLabels": labels}]},
                  identifier={"pattern": [suite]}, field="expanded",
                  children=[{"targetConfigured": {"label": label}} for label in labels]),
            event("configuration", {"mnemonic": "k8-fastbuild"}, identifier={"id": CONFIG_ID}),
        ]
        for label in labels:
            key = {"label": label, "configuration": {"id": CONFIG_ID}}
            result = key | {"run": 1, "shard": 1, "attempt": 1}
            log_uri = (self.log_dir(label) / "test.log").as_uri()
            outputs = [{"name": "test.log", "uri": log_uri}]
            if label != ORDINARY:
                outputs.append({"name": ZIP_OUTPUT, "uri": self.zip_path(label).as_uri()})
            cached = caches.get(label)
            result_data = {"status": "PASSED", "testActionOutput": outputs,
                           "testAttemptStartMillisEpoch": "80" if cached else "110"}
            if cached == "local":
                result_data["cachedLocally"] = True
            if cached == "remote":
                result_data["executionInfo"] = {"cachedRemotely": True}
            self.events += [
                event("targetConfigured", {"testSize": "SMALL"}, identifier={"label": label}, field="configured",
                      children=[{"targetCompleted": key}]),
                event("targetCompleted", {"success": True}, identifier=key, field="completed",
                      children=[{"testSummary": key}, {"testResult": result}]),
                event("testResult", result_data, identifier=result),
                event("testSummary", {"overallStatus": "PASSED", "totalRunCount": 1, "totalNumCached": int(bool(cached)),
                                      "passed": [{"uri": log_uri}]}, identifier=key),
            ]
        self.events += [event("buildFinished", {"overallSuccess": True, "exitCode": {"name": "SUCCESS"},
                                               "finishTimeMillis": "120"}, field="finished"),
                        {"id": {"buildMetrics": {}}, "lastMessage": True, "buildMetrics": {}}]

    def log_dir(self, label):
        return self.root / "bazel-testlogs" / label[2:].replace(":", "/")

    def zip_path(self, label):
        return self.log_dir(label) / "test.outputs/outputs.zip"

    def archive(self, label, entries):
        path = self.zip_path(label)
        path.parent.mkdir(parents=True, exist_ok=True)
        with ZipFile(path, "w") as archive:
            for name, contents in entries:
                archive.writestr(name, contents)

    def find(self, kind, label=None):
        return next(item for item in self.events if kind in item["id"]
                    and (label is None or item["id"][kind]["label"] == label))

    def write_bep(self):
        self.bep.write_text("".join(json.dumps(item) + "\n" for item in self.events))

    def reject(self, reason):
        with self.assertRaisesRegex(ReceiptError, reason):
            self.check()


class EvidenceContract(EvidenceFixture):
    def setUp(self):
        super().setUp()
        self.source = self.root / "proof/input.rs"
        self.source.parent.mkdir()
        self.source.write_text("proof candidate")
        identity = proof_identity(owner=PROOF, engine="kani", sources={"proof/input.rs": sha256(self.source)},
                                  features=("unwind=1",), tools={"kani": "pinned"}, properties=("lemma",))
        self.receipt = {"schema": 1, "identity": identity, "candidate_sha256": candidate_sha256(identity),
                        "status": "complete", "domain": "fixture", "trust": ["fixture"], "cost": {"cases": 4}}
        self.archive(PROOF, [(PROOF_OUTPUT, json.dumps(self.receipt))])
        self.archive(WITNESS, [("witness.json", '[{"result": "checked"}]')])
        self.archive(BROWSER, [("chromedriver.log", "retained")])
        self.invocation(SUITE, [PROOF, WITNESS, BROWSER, ORDINARY],
                        [f"--config={CONFIG}", f"--remote_executor={NATIVELINK_ENDPOINT}",
                         f"--remote_cache={NATIVELINK_ENDPOINT}"], metadata=[
                             event("buildMetadata", {"metadata": {"QA_CANDIDATE": CANDIDATE}}),
                             event("workspaceStatus", {"item": [
                                 {"key": "STABLE_SIM_REVISION", "value": CANDIDATE},
                                 {"key": "STABLE_SIM_DIRTY", "value": "false"},
                                 {"key": "STABLE_SIM_FINGERPRINT", "value": "f" * 64},
                             ]}),
                        ], caches={WITNESS: "local", BROWSER: "remote"})

    def check(self):
        self.write_bep()
        return check(self.bep, CANDIDATE, INVOCATION, self.root, proofs=PROOFS, witnesses=WITNESSES,
                     required_checks={ORDINARY})

    def test_complete_with_executed_and_cached_evidence(self):
        report = self.check()
        self.assertEqual(report["candidate"], CANDIDATE)
        self.assertEqual(report["invocation_id"], INVOCATION)
        self.assertEqual(report["workspace_fingerprint"], "f" * 64)
        tests = {item["label"]: item for item in report["tests"]}
        self.assertEqual({label: item["mode"] for label, item in tests.items()},
                         {PROOF: "executed", WITNESS: "cached-local", BROWSER: "cached-remote", ORDINARY: "executed"})
        self.assertEqual(tests[PROOF]["configuration"], CONFIG_ID)
        self.assertEqual(tests[PROOF]["evidence"]["members"],
                         [{"member": PROOF_OUTPUT, "candidate_sha256": self.receipt["candidate_sha256"]}])
        self.assertEqual(tests[WITNESS]["evidence"]["members"][0]["member"], "witness.json")
        self.assertEqual(tests[BROWSER]["evidence"]["sha256"], sha256(self.zip_path(BROWSER)))
        self.assertNotIn("evidence", tests[ORDINARY])

    def test_legacy_cli_writes_the_ci_report(self):
        expected = self.check()
        output = self.root / "qa-evidence.json"
        args = ["qa_evidence.py", "--bep", str(self.bep), "--candidate", CANDIDATE,
                "--invocation-id", INVOCATION, "--report", str(output), "--workspace", str(self.root)]
        with patch("sys.argv", args), patch("qa_evidence.check", return_value=expected) as ci_check, \
                redirect_stdout(StringIO()):
            self.assertEqual(main(), 0)
        ci_check.assert_called_once_with(self.bep, CANDIDATE, INVOCATION, self.root, suite="//:test")
        self.assertEqual(json.loads(output.read_text()), expected)

    def test_suite_expansion_cannot_prove_which_cases_ran(self):
        options = self.find("optionsParsed")["optionsParsed"]["cmdLine"]
        for args in (["--test_arg=--exact", "--test_arg=no_such_case"], ["--test_arg=--list"]):
            with self.subTest(args=args):
                options.extend(args)
                self.reject("--test_arg")
                del options[-len(args):]

    def test_wrong_candidate_and_configuration(self):
        for event_kind, field, value, reason in [
            ("started", "uuid", "619d2675-fa30-4c96-a00d-2ae4105de6f3", "requested test invocation"),
            ("buildMetadata", "metadata", {"QA_CANDIDATE": "b" * 40}, "wrong BEP candidate"),
            ("workspaceStatus", "item", [{"key": "STABLE_SIM_DIRTY", "value": "true"}], "clean requested candidate"),
            ("optionsParsed", "cmdLine", ["--config=local"], "expected only the nativelink configuration"),
            ("optionsParsed", "cmdLine", ["--config=nativelink", "--remote_executor=grpc://127.0.0.1:50051",
                                          f"--remote_cache={NATIVELINK_ENDPOINT}"], "wrong effective nativelink remote_executor"),
        ]:
            with self.subTest(field=field):
                original = deepcopy(self.events)
                self.find(event_kind)[event_kind][field] = value
                self.reject(reason)
                self.events = original

    def test_absent_and_duplicate_results(self):
        for kind in ("targetConfigured", "testResult", "testSummary"):
            with self.subTest(kind=kind):
                original = self.events[:]
                item = self.find(kind, WITNESS)
                self.events.remove(item)
                self.reject("missing")
                self.events.insert(-1, item)
                self.events.insert(-1, item)
                self.reject("duplicate BEP event")
                self.events = original

    def test_incomplete_stream_and_empty_selection(self):
        last = self.events.pop()
        self.reject("missing BEP lastMessage")
        self.events.append(last)
        self.find("pattern")["expanded"]["testSuiteExpansions"][0]["testLabels"] = []
        self.reject("missing, empty or duplicate root test suite")

    def test_excluded_evidence_owner_and_unexpected_result(self):
        pattern = self.find("pattern")
        labels = pattern["expanded"]["testSuiteExpansions"][0]["testLabels"]
        child = {"targetConfigured": {"label": PROOF}}
        labels.remove(PROOF)
        pattern["children"].remove(child)
        self.reject("excluded required evidence owners")
        labels.append(PROOF)
        pattern["children"].append(child)
        labels.remove(ORDINARY)
        ordinary = {"targetConfigured": {"label": ORDINARY}}
        pattern["children"].remove(ordinary)
        self.reject("excluded required evidence owners.*ordinary")
        labels.append(ORDINARY)
        pattern["children"].append(ordinary)
        self.find("testResult", ORDINARY)["id"]["testResult"]["label"] = "//excluded:test"
        self.reject("excluded/unexpected testResult")

    def test_wrong_result_configuration(self):
        self.find("testResult", PROOF)["id"]["testResult"]["configuration"] = {"id": "b" * 64}
        self.reject("excluded/unexpected testResult")

    def test_stale_execution_and_cache_disagreement(self):
        self.find("testResult", PROOF)["testResult"]["testAttemptStartMillisEpoch"] = "80"
        self.reject("stale executed test result")
        self.find("testSummary", PROOF)["testSummary"]["totalNumCached"] = 1
        self.reject("inconsistent cache evidence")

    def test_generated_proof_input_must_be_retained_and_match(self):
        generated = "Generated.tla"
        content = b"finite generated decision table"
        proof = Proof("tlc", ("proof/input.rs",), ("workers=1",), {"tlc": "pinned"},
                      ("Agreement",), "model.cfg", (generated,))
        config = b"INVARIANT Agreement"
        identity = proof_identity(
            owner=PROOF, engine=proof.engine, features=proof.features, tools=proof.tools,
            properties=proof.properties,
            sources={"input.rs": sha256(self.source), "Model.cfg": hashlib.sha256(config).hexdigest(),
                     generated: hashlib.sha256(content).hexdigest()},
        )
        receipt = self.receipt | {"identity": identity, "candidate_sha256": candidate_sha256(identity)}
        entries = [(PROOF_OUTPUT, json.dumps(receipt)), ("model.cfg", config), (generated, content)]
        self.archive(PROOF, entries)
        with ZipFile(self.zip_path(PROOF)) as archive:
            self.assertEqual(read_proof(archive, PROOF, proof, self.root)["candidate_sha256"],
                             receipt["candidate_sha256"])
        for replacement, reason in [(None, "archive member"), (b"different", "wrong candidate or proof inputs")]:
            with self.subTest(replacement=replacement):
                self.archive(PROOF, entries[:-1] + ([(generated, replacement)] if replacement is not None else []))
                with ZipFile(self.zip_path(PROOF)) as archive, self.assertRaisesRegex(ReceiptError, reason):
                    read_proof(archive, PROOF, proof, self.root)

    def test_stale_proof_and_misattributed_proof(self):
        self.source.write_text("different candidate")
        self.reject("wrong candidate or proof inputs")
        self.source.write_text("proof candidate")
        self.receipt["identity"]["owner"] = WITNESS
        self.receipt["candidate_sha256"] = candidate_sha256(self.receipt["identity"])
        self.archive(PROOF, [(PROOF_OUTPUT, json.dumps(self.receipt))])
        self.reject("wrong candidate or proof inputs")

    def test_rehashed_receipt_cannot_change_pinned_claim(self):
        for field, value in (("properties", ["different lemma"]), ("features", ["unwind=0"]),
                             ("tools", {"kani": "not pinned"})):
            with self.subTest(field=field):
                receipt = deepcopy(self.receipt)
                receipt["identity"][field] = value
                receipt["candidate_sha256"] = candidate_sha256(receipt["identity"])
                self.archive(PROOF, [(PROOF_OUTPUT, json.dumps(receipt))])
                self.reject("wrong candidate or proof inputs")

    def test_missing_empty_and_duplicate_receipts(self):
        for entries, reason in [
            ([], "empty archive"),
            ([("log", "not evidence")], "missing or duplicate archive member"),
            ([("log", "not evidence"), (PROOF_OUTPUT, "")], "empty archive member"),
            ([(PROOF_OUTPUT, "first"), (PROOF_OUTPUT, "second")], "duplicate archive members"),
        ]:
            with self.subTest(entries=entries), catch_warnings():
                simplefilter("ignore", UserWarning)
                self.archive(PROOF, entries)
                self.reject(reason)

    def test_empty_witness_and_wrong_archive_uri(self):
        self.archive(WITNESS, [("witness.json", "{}")])
        self.reject("empty witness")
        self.archive(WITNESS, [("witness.json", '[{"result": "checked"}]')])
        self.find("testResult", BROWSER)["testResult"]["testActionOutput"][1]["uri"] = self.zip_path(WITNESS).as_uri()
        self.reject("archive URI does not identify its retained test output")

    def test_simulator_runtime_binding(self):
        runner = self.root / "tools/run-simulations.py"
        runner.parent.mkdir()
        runner.write_text("candidate runner")
        label = SIM_PACKAGE + "mixed_topics"
        case = simulation_case("tests::native::topics::mixed_topic_lifetimes")
        manifest = simulation_manifest(runner, [case])

        def read(value):
            self.archive(label, [("simulations/run-fixture/manifest.json", json.dumps(value))])
            with ZipFile(self.zip_path(label)) as archive:
                return read_witness(archive, SIM_MANIFEST, label, self.root)

        for invalid in (
            manifest | {"status": "failed"},
            manifest | {"cases": [case, case]},
            simulation_manifest(runner, [simulation_case("unrelated")]),
            manifest | {"cases": [case | {"failure": "timeout", "exit_status": 1}]},
            manifest | {"cases": [case | {"seed": 1, "seed_selection": "explicit"}]},
            simulation_manifest(runner, [case], helper=False),
        ):
            with self.subTest(invalid=invalid), self.assertRaises(ReceiptError):
                read(invalid)
        self.assertEqual(read(manifest)["runtime_sha256"], manifest["proof"]["sha256"])
        runner.write_text("changed runner")
        with self.assertRaisesRegex(ReceiptError, "stale or incomplete simulation result"):
            read(manifest)

    def test_announced_digest_binds_retained_archive(self):
        output = self.find("testResult", WITNESS)["testResult"]["testActionOutput"][1]
        output["digest"] = sha256(self.zip_path(WITNESS))
        self.check()
        self.archive(WITNESS, [("witness.json", '[{"result": "another run"}]')])
        self.reject("archive digest")

    def test_archive_not_announced_by_result(self):
        self.find("testResult", BROWSER)["testResult"]["testActionOutput"].pop()
        self.reject("missing archived output URI")


class RegionalEvidenceContract(EvidenceFixture):
    def setUp(self):
        super().setUp()
        self.invocation(REGIONAL_SUITE, sorted(REGIONAL_OWNERS), ["--config=local", "--cache_test_results=false"])
        runner = self.root / "tools/run-simulations.py"
        runner.parent.mkdir()
        runner.write_text("candidate runner")
        self.manifests = {}
        for label, contract in REGIONAL_SIMULATIONS.items():
            explicit = {"branch_lifetime_replay", "weighted_fanout_replay", "routed_media_recovery"}
            case = simulation_case(contract.case, 1 if label.split(":")[1] in explicit else None)
            manifest = simulation_manifest(runner, [case | {"reached": list(contract.claims)}])
            if contract.case_prefix:
                manifest["selection"].update(filter=contract.case_prefix, exact=False)
                manifest["cases"].append(manifest["cases"][0] | {"case": contract.case_prefix + "another", "reached": []})
            self.manifests[label] = manifest
            self.save_manifest(label)
        self.frames = {name: name.encode() for name in CATALOG_WIRE}
        self.catalog = {
            "schema": 1,
            "projection": {"initial_revision": 22, "current_revision": 23, "publication_id": "first-publication",
                           "wire": {name: hashlib.sha256(frame).hexdigest() for name, frame in self.frames.items()}},
            "schedule": [{"action": action, "state": {"live": [{"rows": []}, {"rows": rows}]}}
                         for action, rows in [("init", []), ("initial_page_1", []), ("publish_first", []),
                                              ("lose_wake", []), ("initial_page_2", []), ("periodic_requery", []),
                                              ("query_page_1", []), ("query_page_2", ["publisher"])]],
        }
        self.save_catalog()

    def save_manifest(self, label, member=None):
        if member is None:
            prefix = "regional-replay-fixture/nominal/" if label == DIRECTED_REPLAY_OWNER else ""
            member = prefix + "simulations/run-fixture/manifest.json"
        self.archive(label, [(member, json.dumps(self.manifests[label]))])

    def save_catalog(self):
        self.archive(CATALOG_OWNER, [("catalog_watch_replay.json", json.dumps(self.catalog)), *self.frames.items()])

    def check(self, control=False):
        self.write_bep()
        return check_regional(self.bep, self.root, exercise_missing_claim_control=control)

    def test_ci_requires_both_regional_and_media_evidence_from_the_same_archive(self):
        public = SIM_PACKAGE + "public_rtc_same_worker"
        soak = SIM_PACKAGE + "production_soak"
        protected = self.manifests[soak]["cases"][1]["case"]
        claim = {"grade": "decoded", "predicate": "fresh-base", "direction": "publish-to-subscribe", "path": "regional"}
        media = {public: [("public", claim, 1)], soak: [(protected, claim, 1)]}
        owners = ci_witnesses(media)
        self.assertTrue(REGIONAL_OWNERS | media.keys() <= owners.keys())
        self.manifests[public] = simulation_manifest(self.root / "tools/run-simulations.py", [simulation_case("public")])

        def verify(label):
            self.save_manifest(label)
            with ZipFile(self.zip_path(label)) as archive:
                pattern, = owners[label][1]
                return read_witness(archive, pattern, label, self.root, media.get(label, ()))

        for label in (public, soak):
            with self.assertRaises(MissingMediaClaim):
                verify(label)
            manifest = self.manifests[label]
            manifest["cases"][-1]["media_receipt"] = {
                "version": 1, "runtime_sha256": manifest["proof"]["sha256"],
                "claims": [claim | {"sample_min_frames": 1}],
            }
            verify(label)
        for label in (soak, MISSING_CLAIM_OWNER):
            self.manifests[label]["cases"][0]["reached"].pop()
            with self.assertRaisesRegex(ReceiptError, "missing reached claim"):
                verify(label)

    def test_exact_owners_and_claim_control_cli_does_not_modify_archive(self):
        report = self.check()
        checked = {item["label"]: item for item in report["tests"]}
        self.assertEqual(set(checked), {CATALOG_OWNER, *[SIM_PACKAGE + name for name in (
            "branch_lifetime_replay", "weighted_fanout_replay", "production_soak", "regional_discovery_reconnect",
            "routed_media_recovery", "regional_replay_contract", "regional_latest", "regional_reliable", "regional_unreliable",
        )]})
        self.assertTrue(all(item["mode"] == "executed" for item in checked.values()))
        self.assertEqual(checked[CATALOG_OWNER]["evidence"]["projection"]["publication_id"], "first-publication")
        self.assertEqual(checked[DIRECTED_REPLAY_OWNER]["evidence"]["case"].split("::")[-1], "directed_cut_and_repair")
        archive = self.zip_path(MISSING_CLAIM_OWNER)
        before = archive.read_bytes()
        stdout = StringIO()
        with patch("sys.argv", ["qa_evidence.py", "--stage=regional-histories", f"--bep={self.bep}",
                                f"--workspace={self.root}", "--exercise-missing-claim-control"]), redirect_stdout(stdout):
            self.assertEqual(main(), 0)
        self.assertIn("Missing-claim control rejected", stdout.getvalue())
        self.assertIn("missing reached claim control-withdrawal-demand-drain", stdout.getvalue())
        self.assertEqual(archive.read_bytes(), before)

    def test_missing_and_extra_owners(self):
        pattern = self.find("pattern")
        labels = pattern["expanded"]["testSuiteExpansions"][0]["testLabels"]
        topics = SIM_PACKAGE + "regional_latest"
        self.manifests[topics]["cases"][0]["case"] = "tests::native::topics::mixed_topic_lifetimes"
        self.manifests[topics]["selection"]["filter"] = self.manifests[topics]["cases"][0]["case"]
        self.save_manifest(topics)
        self.reject("expected regional case .*fabric_wan_diamond_converges")
        labels.remove(topics)
        pattern["children"].remove({"targetConfigured": {"label": topics}})
        self.reject("regional_contract_histories evidence owners: missing.*regional_latest")
        labels.extend([topics, ORDINARY])
        pattern["children"].extend({"targetConfigured": {"label": label}} for label in (topics, ORDINARY))
        self.reject("regional_contract_histories evidence owners: missing \\[\\]; excluded/unexpected.*ordinary")

    def test_stale_cached_remote_and_filtered_invocations_are_rejected(self):
        result = self.find("testResult", DIRECTED_REPLAY_OWNER)["testResult"]
        summary = self.find("testSummary", DIRECTED_REPLAY_OWNER)["testSummary"]
        result["testAttemptStartMillisEpoch"] = "99"
        self.reject("stale executed test result")
        result["testAttemptStartMillisEpoch"] = "110"
        for cache_flags in ({"cachedLocally": True}, {"executionInfo": {"cachedRemotely": True}}):
            with self.subTest(cache_flags=cache_flags):
                result.update(cache_flags)
                summary["totalNumCached"] = 1
                self.reject("expected a fresh local test result")
                for key in cache_flags:
                    del result[key]
        summary["totalNumCached"] = 0
        options = self.find("optionsParsed")["optionsParsed"]["cmdLine"]
        for option, reason in [(f"--remote_executor={NATIVELINK_ENDPOINT}", "local execution"),
                               ("--test_filter=smaller", "excluded-test filter"),
                               ("--test_arg=--skip", "--test_arg")]:
            with self.subTest(option=option):
                options.append(option)
                self.reject(reason)
                options.pop()

    def test_archive_must_be_the_announced_owner_output(self):
        result = self.find("testResult", DIRECTED_REPLAY_OWNER)["testResult"]
        result["testActionOutput"][1]["uri"] = self.zip_path(MISSING_CLAIM_OWNER).as_uri()
        self.reject("archive URI does not identify its retained test output")
        result["testActionOutput"][1]["uri"] = self.zip_path(DIRECTED_REPLAY_OWNER).as_uri()
        self.save_manifest(DIRECTED_REPLAY_OWNER, "regional-replay-fixture/original/simulations/run-fixture/manifest.json")
        self.reject("missing or duplicate archive member.*nominal")

    def test_cannot_combine_passing_cases_from_different_simulators(self):
        cases = self.manifests[DIRECTED_REPLAY_OWNER]["cases"]
        self.manifests[DIRECTED_REPLAY_OWNER] = simulation_manifest(self.root / "tools/run-simulations.py", cases, binary="d")
        self.save_manifest(DIRECTED_REPLAY_OWNER)
        self.reject("runtime mismatch")

    def test_each_required_claim_is_case_scoped_and_exact(self):
        for label, contract in REGIONAL_SIMULATIONS.items():
            for token in contract.claims:
                with self.subTest(label=label, token=token):
                    # A superstring, or a report from a neighboring passing case, cannot supply the claim.
                    cases = self.manifests[label]["cases"]
                    cases[0]["reached"] = [claim if claim != token else token + "-suffix" for claim in contract.claims]
                    if len(cases) > 1:
                        cases[1]["reached"] = [token]
                    self.save_manifest(label)
                    self.reject(f"missing reached claim {token}")
                    cases[0]["reached"] = list(contract.claims)
                    self.save_manifest(label)

    def test_catalog_rejects_bad_projection_schedule_and_wire(self):
        self.catalog["projection"]["publication_id"] = " "
        self.save_catalog()
        self.reject("invalid catalog first-publication projection")
        self.catalog["projection"]["publication_id"] = "first-publication"
        self.catalog["schedule"][3]["action"] = "deliver_wake"
        self.save_catalog()
        self.reject("did not recover the missed first publication")
        self.catalog["schedule"][3]["action"] = "lose_wake"
        self.frames["initial_page_2.frame"] = b"different frame"
        self.save_catalog()
        self.reject("wire digests do not match")

    def test_directed_replay_requires_passing_nominal_and_suite_result(self):
        manifest = self.manifests[DIRECTED_REPLAY_OWNER]
        manifest["cases"][0]["status"] = "failed"
        self.save_manifest(DIRECTED_REPLAY_OWNER)
        self.reject("expected a passing simulation case")
        manifest["cases"][0]["status"] = "passed"
        manifest["history"] = {"sha256": "1" * 64}
        self.save_manifest(DIRECTED_REPLAY_OWNER)
        self.reject("expected the authored nominal selection")
        manifest["history"] = None
        self.save_manifest(DIRECTED_REPLAY_OWNER)
        self.find("testSummary", DIRECTED_REPLAY_OWNER)["testSummary"]["overallStatus"] = "FAILED"
        self.reject("expected one passing test result and summary")


class MediaQualificationTest(EvidenceFixture):
    def test_media_requires_one_runtime_and_authored_selection(self):
        labels = [SIM_PACKAGE + "public_rtc_" + placement for placement in ("same_worker", "cross_worker")]
        self.invocation(MEDIA_SUITE, [MEDIA_LINT, *labels], ["--config=local", "--cache_test_results=false"])
        self.write_bep()
        runner = self.root / "tools/run-simulations.py"
        runner.parent.mkdir()
        runner.write_text("candidate runner")
        claim = {"grade": "decoded", "predicate": "fresh-base"}
        requirements = {label: [(label.split(":")[1], claim, 5)] for label in labels}

        def retain(label, **kwargs):
            case = simulation_case(requirements[label][0][0])
            manifest = simulation_manifest(runner, [case], **kwargs)
            case["media_receipt"] = {"version": 1, "runtime_sha256": manifest["proof"]["sha256"],
                                     "claims": [claim | {"sample_min_frames": 5}]}
            self.save(label, manifest)
            return manifest

        with patch("qa_evidence.media_requirements", return_value=requirements):
            retain(labels[0])
            retain(labels[1])
            check_media(self.bep, self.root)
            retain(labels[1], binary="d")
            with self.assertRaisesRegex(ReceiptError, "runtime mismatch"):
                check_media(self.bep, self.root)
            manifest = retain(labels[1])
            manifest["selection"]["from_seed"] = 3
            manifest["cases"][0].update(seed=3, seed_selection="explicit")
            self.save(labels[1], manifest)
            with self.assertRaisesRegex(ReceiptError, "authored nominal"):
                check_media(self.bep, self.root)

    def save(self, label, manifest):
        self.archive(label, [("simulations/run-fixture/manifest.json", json.dumps(manifest))])

    def test_green_case_needs_exact_decoded_witness(self):
        runtime = "b" * 64
        selected = {"predicate": "fresh-base", "grade": "decoded", "direction": "publish-to-receive",
                    "path": "regional"}
        claim = {**selected, "sample_min_frames": 5}
        receipt = {"version": 1, "runtime_sha256": runtime, "claims": [claim]}
        record = {"case": "expected", "status": "passed", "failure": None, "media_receipt": receipt}
        manifest = {"cases": [record]}
        selectors = [("expected", selected, 5)]
        self.assertEqual(media_matches(PROOF, manifest, selectors, runtime), [("expected", claim)])
        self.assertIn("missing media claim fresh-base", media_missing_claim_control(
            PROOF, manifest, selectors, runtime, "expected", claim,
        ))
        for substituted in ({**claim, "grade": "encoded"}, {**claim, "sample_min_frames": 4},
                            {**claim, "path": "direct-wan"}):
            with self.subTest(substituted=substituted):
                receipt["claims"] = [substituted]
                with self.assertRaisesRegex(MissingMediaClaim, "missing media claim fresh-base"):
                    media_matches(PROOF, manifest, selectors, runtime)
        receipt["claims"] = [claim]
        receipt["runtime_sha256"] = "c" * 64
        with self.assertRaisesRegex(MissingMediaClaim, "missing media claim fresh-base"):
            media_matches(PROOF, manifest, selectors, runtime)


if __name__ == "__main__":
    unittest.main()
