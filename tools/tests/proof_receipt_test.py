"""Check receipt composition without running or impersonating a proof engine."""

from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from proof_receipt import ReceiptError, candidate_sha256, check_receipts, proof_identity, write_receipt
from proof_resources import measure


class ProofReceiptTest(unittest.TestCase):
    def setUp(self):
        cases = (
            ("tlc", "Model.tla", "2.19", "TypeOK", {"distinct": 14}),
            ("kani", "harness.rs", "0.68.0", "wrap reached", {"properties": 21}),
            ("verus", "verified.rs", "0.2026.11.22.1ce6a59", "bounded sum", {"smt_queries": 1}),
        )
        self.expected = []
        self.receipts = []
        with tempfile.TemporaryDirectory() as root:
            for engine, source, pin, property_name, cost in cases:
                identity = proof_identity(
                    owner=f"//fixture:{engine}", engine=engine, sources={source: "a" * 64},
                    features=("example-domain",), tools={engine: pin}, properties=(property_name,),
                )
                output = Path(root) / engine
                output.mkdir()
                write_receipt(output, identity, domain="fixture", trust=("fixture",), cost=cost)
                self.expected.append(identity)
                self.receipts.append(json.loads((output / "proof_receipt.json").read_text()))

    def test_mixed_results_match_expected_identities(self):
        check_receipts(reversed(self.receipts), self.expected)

    def test_self_consistent_stale_input_is_not_the_expected_candidate(self):
        changed = deepcopy(self.receipts)
        kani = changed[1]
        kani["identity"]["sources"]["harness.rs"] = "b" * 64
        kani["candidate_sha256"] = candidate_sha256(kani["identity"])
        with self.assertRaisesRegex(ReceiptError, "//fixture:kani: wrong candidate or proof inputs"):
            check_receipts(changed, self.expected)

    def test_incomplete_outcome_is_not_cured_by_other_engines(self):
        changed = deepcopy(self.receipts)
        changed[2]["status"] = "incomplete"
        with self.assertRaisesRegex(ReceiptError, "//fixture:verus: incomplete proof outcome"):
            check_receipts(changed, self.expected)


@unittest.skipUnless(sys.platform == "linux", "resource evidence is collected on Linux")
class ProofResourceTest(unittest.TestCase):
    def test_same_child_status_io_and_rss(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, {"TEST_UNDECLARED_OUTPUTS_DIR": root}):
            result = measure([sys.executable, "-c", "import sys; print(sys.stdin.read()); print('control', file=sys.stderr); sys.exit(7)"],
                             "negative", input="x" * (128 * 1024))
            self.assertEqual((result.returncode, result.stdout, result.stderr), (7, "x" * (128 * 1024) + "\n", "control\n"))
            observed = json.loads((Path(root) / "proof-resources/negative.json").read_text())
            self.assertEqual(observed["exit_status"], 7)
            self.assertGreater(observed["peak_rss_kib"], 0)
            self.assertGreater(observed["elapsed_us"], 0)
            self.assertLessEqual(observed["start_ms"], observed["finish_ms"])

    def test_timeout_never_writes_a_completed_record(self):
        with tempfile.TemporaryDirectory() as root, patch.dict(os.environ, {"TEST_UNDECLARED_OUTPUTS_DIR": root}):
            with self.assertRaises(subprocess.TimeoutExpired) as timeout:
                measure([sys.executable, "-c", "import time; print('working', flush=True); time.sleep(60)"],
                        "timed-out", timeout=0.5, merge_stderr=True)
            self.assertEqual(timeout.exception.stdout, b"working\n")
            self.assertIsNone(timeout.exception.stderr)
            self.assertFalse((Path(root) / "proof-resources").exists())


if __name__ == "__main__":
    unittest.main()
