"""Check receipt composition without running or impersonating a proof engine."""

from copy import deepcopy
import json
from pathlib import Path
import tempfile
import unittest

from proof_receipt import ReceiptError, candidate_sha256, check_receipts, proof_identity, write_receipt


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


if __name__ == "__main__":
    unittest.main()
