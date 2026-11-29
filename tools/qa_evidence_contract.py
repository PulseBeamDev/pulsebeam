"""Positive and fail-closed controls for the CI evidence postcheck."""

from copy import deepcopy
import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from warnings import catch_warnings, simplefilter
from zipfile import ZipFile

from proof_receipt import ReceiptError, candidate_sha256, proof_identity
from qa_evidence import (CONFIG, NATIVELINK_ENDPOINT, PROOF_OUTPUT, SIM_MANIFEST, SIM_REPLAY_TARGETS, SUITE,
                         ZIP_OUTPUT, Proof, check, read_proof, read_witness, sha256)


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


class EvidenceContract(unittest.TestCase):
    def setUp(self):
        temp = self.enterContext(tempfile.TemporaryDirectory())
        self.root = Path(temp).resolve()
        self.bep = self.root / "test.bep.jsonl"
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
        labels = [PROOF, WITNESS, BROWSER, ORDINARY]
        self.events = [
            event("started", {"uuid": INVOCATION, "command": "test", "workspaceDirectory": str(self.root),
                              "startTimeMillis": "100"}),
            event("buildMetadata", {"metadata": {"QA_CANDIDATE": CANDIDATE}}),
            event("workspaceStatus", {"item": [{"key": "STABLE_SIM_REVISION", "value": CANDIDATE},
                                               {"key": "STABLE_SIM_DIRTY", "value": "false"},
                                               {"key": "STABLE_SIM_FINGERPRINT", "value": "f" * 64}]}),
            event("optionsParsed", {"cmdLine": [f"--config={CONFIG}", f"--remote_executor={NATIVELINK_ENDPOINT}",
                                                f"--remote_cache={NATIVELINK_ENDPOINT}"]}),
            event("pattern", {"testSuiteExpansions": [{"suiteLabel": SUITE, "testLabels": labels}]},
                  identifier={"pattern": [SUITE]}, field="expanded",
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
            cached = label == WITNESS or label == BROWSER
            result_data = {"status": "PASSED", "testActionOutput": outputs,
                           "testAttemptStartMillisEpoch": "80" if cached else "110"}
            if label == WITNESS:
                result_data["cachedLocally"] = True
            if label == BROWSER:
                result_data["executionInfo"] = {"cachedRemotely": True}
            self.events += [
                event("targetConfigured", {"testSize": "SMALL"}, identifier={"label": label}, field="configured",
                      children=[{"targetCompleted": key}]),
                event("targetCompleted", {"success": True}, identifier=key, field="completed",
                      children=[{"testSummary": key}, {"testResult": result}]),
                event("testResult", result_data, identifier=result),
                event("testSummary", {"overallStatus": "PASSED", "totalRunCount": 1, "totalNumCached": int(cached),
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

    def check(self):
        self.bep.write_text("".join(json.dumps(item) + "\n" for item in self.events))
        return check(self.bep, CANDIDATE, INVOCATION, self.root, proofs=PROOFS, witnesses=WITNESSES,
                     required_checks={ORDINARY})

    def reject(self, reason):
        with self.assertRaisesRegex(ReceiptError, reason):
            self.check()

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

    def test_wrong_candidate_and_configuration(self):
        for event_kind, field, value, reason in [
            ("started", "uuid", "619d2675-fa30-4c96-a00d-2ae4105de6f3", "requested test invocation"),
            ("buildMetadata", "metadata", {"QA_CANDIDATE": "b" * 40}, "wrong BEP candidate"),
            ("workspaceStatus", "item", [{"key": "STABLE_SIM_DIRTY", "value": "true"}], "clean requested candidate"),
            ("optionsParsed", "cmdLine", ["--config=local"], "expected only the nativelink configuration"),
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
        label, replay = next(iter(SIM_REPLAY_TARGETS.items()))
        runner = self.root / "tools/run-simulations.py"
        runner.parent.mkdir()
        runner.write_text("candidate runner")
        inputs = {"runner": sha256(runner), "simulator": "b" * 64, "python": "a" * 64}
        identity = json.dumps({"owner": replay, "inputs": inputs}, sort_keys=True).encode()
        digest = hashlib.sha256(identity).hexdigest()
        manifest = {"proof": {"inputs": inputs, "sha256": digest}, "status": "passed", "replay_target": replay,
                    "cases": [{"case": "fixture", "status": "passed"}]}
        self.archive(label, [("simulations/run-fixture/manifest.json", json.dumps(manifest))])
        with ZipFile(self.zip_path(label)) as archive:
            self.assertEqual(read_witness(archive, SIM_MANIFEST, label, self.root)["runtime_sha256"], digest)
            runner.write_text("changed runner")
            with self.assertRaisesRegex(ReceiptError, "stale or incomplete simulation result"):
                read_witness(archive, SIM_MANIFEST, label, self.root)

    def test_archive_not_announced_by_result(self):
        self.find("testResult", BROWSER)["testResult"]["testActionOutput"].pop()
        self.reject("missing archived output URI")


if __name__ == "__main__":
    unittest.main()
