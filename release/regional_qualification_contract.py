"""Exercise claim classification with controlled observations, never deployment."""

import copy
import hashlib
import json
import unittest

from regional_qualification import LOCAL_OUTCOME, LOCAL_SCOPE, check_report, qualify
from regional_stage import StageError, digest, run_stage
from regional_stage_contract import controlled_inputs, expand_measured_fixture


class QualificationContract(unittest.TestCase):
    def setUp(self):
        self.plan, self.capture = controlled_inputs()
        self.candidate = self.plan["candidate"]

    def installed(self, *, decode=True):
        pre = [{"stamp": 1, "source_track": "camera", "at_ms": 100}]
        fresh = [{"stamp": (1 << 15) + i, "source_track": "camera", "at_ms": 2300 + 100 * i}
                 for i in range(5)]
        receipt = {
            **self.candidate, "regional_media": "passed",
            "installed_recovery": {
                "scope": LOCAL_SCOPE, "outcome": LOCAL_OUTCOME,
                "topology": {"origin": "a", "relay": "b", "affected": "c", "direct": "d",
                             "routed_path": ["a", "b", "c"], "direct_path": ["a", "d"],
                             "alternate_routed_path": False},
                "relay_restart": {"prior_generation": 1, "recovered_generation": 2,
                                  "stopped_ms": 12, "restart_requested_ms": 1000, "qualified_ms": 2000},
                "media": {"stamp": {"restored_bit": 1 << 15}, "direct_peak_gap_ms": 200,
                          "routed_decode_gap_ms": 2200, "interruption_observed_ms": 1400,
                          "routed": pre + (fresh if decode else []), "direct": pre + fresh},
                "cleanup_seconds": 0.3,
            },
        }
        data = json.dumps(receipt).encode()
        return {"installed_data": data, "installed_sha256": hashlib.sha256(data).hexdigest()}

    def stage(self):
        sha256 = digest(self.capture)
        return {"stage_plan": self.plan, "capture_sha256": sha256,
                "stage_receipt": run_stage(self.plan, self.capture, expected_capture_sha256=sha256)}

    def reject_claim(self, evidence):
        presented = qualify(self.candidate, **evidence)
        presented["fleet_qualified"] = True
        presented["stage"]["result"] = "measured_passed"
        with self.assertRaisesRegex(StageError, "not supported by the pinned evidence"):
            check_report(presented, self.candidate, **evidence)

    def test_local_recovery_alone_is_never_fleet_qualification(self):
        empty = qualify(self.candidate)
        self.assertEqual(empty["installed_recovery"]["result"], "unmeasured")
        self.assertEqual(empty["stage"]["result"], "unmeasured")
        evidence = self.installed()
        report = qualify(self.candidate, **evidence)
        self.assertEqual(report["installed_recovery"]["result"], "locally_measured")
        self.assertEqual(report["stage"]["result"], "unmeasured")
        self.reject_claim(evidence)
        with self.assertRaisesRegex(StageError, "post-cut decode"):
            qualify(self.candidate, **self.installed(decode=False))

    def test_rehearsal_pass_does_not_qualify_fleet(self):
        evidence = {**self.installed(), **self.stage()}
        self.assertTrue(evidence["stage_receipt"]["stage_checks_passed"])
        report = qualify(self.candidate, **evidence)
        self.assertEqual(report["stage"]["result"], "rehearsed")
        self.assertFalse(report["fleet_qualified"])
        self.assertEqual(check_report(report, self.candidate, **evidence), report)
        self.reject_claim(evidence)

    def test_measured_pass_needs_its_own_plan_and_capture_binding(self):
        expand_measured_fixture(self.plan, self.capture)
        evidence = self.stage()
        report = qualify(self.candidate, **evidence)
        self.assertEqual(report["stage"]["result"], "measured_passed")
        self.assertEqual(report["stage"]["environment"], self.plan["environment"])
        self.assertTrue(report["fleet_qualified"])
        self.assertEqual(check_report(report, self.candidate, **evidence), report)
        with self.assertRaisesRegex(StageError, "another candidate"):
            qualify({**self.candidate, "binary_sha256": "f" * 64}, **evidence)
        with self.assertRaisesRegex(StageError, "substituted capture digest"):
            qualify(self.candidate, **{**evidence, "capture_sha256": "f" * 64})
        presented = copy.deepcopy(report)
        presented["stage"]["environment"]["id"] = "another-environment"
        with self.assertRaisesRegex(StageError, "not supported by the pinned evidence"):
            check_report(presented, self.candidate, **evidence)

    def test_missing_region_or_post_cut_sample_never_qualifies(self):
        expand_measured_fixture(self.plan, self.capture)
        evidence = self.stage()
        truncated = copy.deepcopy(evidence["stage_receipt"])
        for key in tuple(truncated["capture"]["cases"]):
            if key.startswith("east-"):
                del truncated["capture"]["cases"][key]
        with self.assertRaisesRegex(StageError, "case coverage"):
            qualify(self.candidate, **{**evidence, "stage_receipt": truncated})
        stream = self.capture["cases"]["west-relay"]["pairs"]["pair"]["routed"]
        stream["samples"] = [frame for frame in stream["samples"] if frame["captured_ms"] < 1000]
        evidence = self.stage()
        report = qualify(self.candidate, **evidence)
        self.assertEqual(report["stage"]["result"], "measured_failed")
        self.assertFalse(report["fleet_qualified"])
        self.reject_claim(evidence)
        print("Negative controls reached: installed and rehearsed evidence cannot qualify fleet; "
              "missing region rejected; complete outage capture without post-cut decode is measured_failed.")


if __name__ == "__main__":
    unittest.main()
