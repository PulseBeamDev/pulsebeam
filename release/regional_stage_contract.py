"""Deterministic stage protocol contract, using supplied observations only."""

import copy
import json
import unittest

from regional_stage import (CAPTURE_SCHEMA, PLAN_SCHEMA, RECEIPT_SCHEMA, StageError,
                            check_receipt, digest, load_json, run_stage)


def controlled_inputs():
    regions = ("west", "east")
    plan = {
        "schema": PLAN_SCHEMA, "run_id": "controlled-001", "mode": "rehearsal",
        "candidate": {"target": "x86_64-unknown-linux-gnu", "archive_sha256": "a" * 64,
                      "binary_sha256": "b" * 64},
        "environment": {"id": "fixture", "scope": "controlled_local"},
        "topology": {"nodes": {}, "paths": {}},
        "clock": {"domain": "fixture-monotonic", "error_ms": 1}, "max_decode_gap_ms": 300,
        "cases": {}, "mtu_probe_count": 3,
        "capacity": {"mix": {}, "target_units": 2, "passing_units": 3, "failing_units": 4},
    }
    capture = {"schema": CAPTURE_SCHEMA, "cases": {}, "mtu": {}}
    for region, peer in (regions, regions[::-1]):
        for role in ("source", "direct", "relay", "alternate", "host"):
            plan["topology"]["nodes"][f"{region}-{role}"] = region
        routed, recovered, direct = (f"{region}-{leg}" for leg in ("routed", "recovered", "direct"))
        paths = {
            routed: [f"{peer}-source", f"{region}-relay", f"{region}-host"],
            recovered: [f"{peer}-source", f"{peer}-alternate", f"{region}-host"],
            direct: [f"{peer}-source", f"{peer}-direct"],
        }
        for path, nodes in paths.items():
            plan["topology"]["paths"][path] = {"nodes": nodes, "mtu_bytes": 1400}
            capture["mtu"][path] = {"packet_bytes": 1400, "sent": 3, "received": 3}
        plan["capacity"]["mix"][region] = {"region": region, "path": routed, "codec": "VP9",
                                           "room_viewers": 5, "rooms_per_unit": 1}
        for kind, fault, window in (
            ("cold", None, 1000), ("path", routed, 1200), ("relay", f"{region}-relay", 1200),
            ("host", f"{region}-host", 2200), ("region", region, 5200), ("rollout", region, 1200),
        ):
            ident = f"{region}-{kind}"
            event = 0 if kind == "cold" else 1000
            end = event + window
            pair = {"source": f"{peer}-camera", "routed_viewer": f"{region}-viewer", "direct_viewer": f"{peer}-control",
                    "routed_path": routed, "recovered_path": recovered if kind == "path" else routed,
                    "direct_path": direct}
            plan["cases"][ident] = {"region": region, "kind": kind, "fault": fault, "event_ms": event,
                                    "end_ms": end, "pairs": {"pair": pair}}
            streams = {}
            for leg in ("routed", "direct"):
                samples = []
                for stamp, time in enumerate(range(100, end, 200), 1):
                    if leg == "routed" and kind not in ("cold", "rollout") and event <= time < event + 400:
                        continue
                    path = pair[f"{leg}_path"]
                    if leg == "routed" and time >= event:
                        path = pair["recovered_path"]
                    samples.append({"viewer": pair[f"{leg}_viewer"], "source": pair["source"], "stamp": stamp,
                                    "path": path, "captured_ms": time, "ingress_ms": time + 2,
                                    "egress_ms": time + (7 if leg == "routed" else 6),
                                    "decoded_ms": time + (9 if leg == "routed" else 7)})
                streams[leg] = {"observed_until_ms": end, "samples": samples}
            capture["cases"][ident] = {
                "event": {"kind": kind, "target": fault, "at_ms": event, "observed": True},
                "rollout_completed_ms": event + 400 if kind == "rollout" else None,
                "pairs": {"pair": streams},
            }
    capacity = {"start_ms": 50, "initial_viewers": 0}
    for point, units in (("ramp", 2), ("passing", 3), ("failing", 4)):
        refused = int(point == "failing")
        capacity[point] = {"at_ms": 50 + 1000 * units,
                           "buckets": {region: {"offered": 5 * units, "decoding": 5 * units - refused,
                                                "refused": refused, "not_decoding": 0, "censored": 0, "missing": 0}
                                       for region in regions}}
    capture["capacity"] = capacity
    capture["plan_sha256"] = digest(plan)
    return plan, capture


def expand_measured_fixture(plan, capture):
    """Synthetic vectors only; no collector or fleet was involved."""
    plan["mode"] = "measured"
    plan["environment"] = {"id": "example-not-observed", "scope": "fleet"}
    for profile in plan["capacity"]["mix"].values():
        profile["rooms_per_unit"] *= 5000
    for point in ("ramp", "passing", "failing"):
        for counts in capture["capacity"][point]["buckets"].values():
            for key in counts:
                counts[key] *= 5000
    capture["plan_sha256"] = digest(plan)


class StageContract(unittest.TestCase):
    def setUp(self):
        self.plan, self.capture = controlled_inputs()

    def stream(self, case="west-relay", leg="routed"):
        return self.capture["cases"][case]["pairs"]["pair"][leg]

    def test_controlled_pipeline_matches_installed_identity_without_claiming_fleet(self):
        receipt = run_stage(self.plan, self.capture)
        self.assertEqual(receipt["schema"], RECEIPT_SCHEMA)
        self.assertEqual(receipt["candidate"], self.plan["candidate"])
        self.assertEqual(receipt["result"], "rehearsed")
        self.assertTrue(receipt["stage_checks_passed"])
        self.assertEqual(receipt["objectives"], {
            "first_fresh_p99_ms": 1000, "added_forwarding_ms": 5,
            "provisional_recovery_p99_ms": {"path": 1000, "relay": 1000, "host": 2000, "region": 5000},
            "ramp_ms": 60000, "ramp_viewers": 100000, "rollout_ms_per_region": 3600000,
        })
        self.assertEqual(receipt["cases"]["west-cold"]["distributions"]["routed_first_ms"], {
            "count": 1, "finite": 1, "unknown": 0, "p99_rank": 1, "p99_upper_ms": 111,
            "p99_9_rank": 1, "p99_9_upper_ms": 111,
        })
        case = receipt["cases"]["east-path"]
        viewer = case["viewers"]["pair"]
        self.assertEqual((viewer["pre_paired_stamps"], viewer["post_paired_stamps"]), (5, 4))
        self.assertEqual((viewer["routed_first_upper_ms"], viewer["direct_first_upper_ms"]), (511, 109))
        self.assertEqual(viewer["paired_first_delta_upper_ms"], 404)
        self.assertEqual(viewer["paired_forwarding_upper_ms"], 5)
        self.assertGreater(viewer["routed_peak_gap_upper_ms"], self.plan["max_decode_gap_ms"])
        self.assertLess(viewer["direct_peak_gap_upper_ms"], self.plan["max_decode_gap_ms"])
        self.assertEqual(receipt["cases"]["west-rollout"]["rollout_upper_ms"], 402)
        self.assertEqual(receipt["capacity"]["headroom_viewers"], 10)
        self.assertEqual(receipt["capacity"]["headroom_ratio"], "1/2")
        self.assertEqual(receipt["capacity"]["tested_failing_viewers"], 40)
        self.assertEqual(receipt["capacity"]["points"]["ramp"]["decoding"], 20)
        self.assertEqual(receipt["mtu"]["east-recovered"]["packet_bytes"], 1400)
        self.assertEqual(receipt["not_exercised"], ["smaller_tunnels", "packet_too_big", "mtu_blackholes",
                                                   "one_million_tiny_rooms"])
        self.assertEqual(check_receipt(self.plan, load_json(json.dumps(receipt)),
                                       expected_capture_sha256=digest(self.capture)), receipt)
        self.assertEqual(receipt["capture"], self.capture)
        print("Rehearsal reached: paired first-decode upper bounds 511/109 ms, "
              "20-viewer ramp, 30/40-viewer capacity bracket; no measured claim.")

    def test_installed_receipt_is_not_stage_evidence(self):
        installed = {**self.plan["candidate"], "regional_media": "passed",
                     "installed_recovery": {"scope": "installed local Linux x86_64 loopback only"}}
        with self.assertRaisesRegex(StageError, "receipt schema or missing capture"):
            check_receipt(self.plan, installed, expected_capture_sha256=digest(self.capture))

    def test_stale_candidate_run_environment_and_event(self):
        receipt = run_stage(self.plan, self.capture)
        for field, value in (("archive_sha256", "c" * 64), ("binary_sha256", "c" * 64), ("target", "other")):
            with self.subTest(candidate_field=field):
                expected = copy.deepcopy(self.plan)
                expected["candidate"][field] = value
                with self.assertRaisesRegex(StageError, "different plan/candidate/run"):
                    check_receipt(expected, receipt, expected_capture_sha256=digest(self.capture))
        for expected in ({**self.plan, "run_id": "controlled-002"},
                         {**self.plan, "environment": {**self.plan["environment"], "id": "other"}}):
            with self.assertRaisesRegex(StageError, "different plan/candidate/run"):
                run_stage(expected, self.capture)
        self.capture["cases"]["west-relay"]["event"]["at_ms"] -= 1
        with self.assertRaisesRegex(StageError, "stale event time"):
            run_stage(self.plan, self.capture)

    def test_structural_truncation_and_wrong_region(self):
        with self.assertRaisesRegex(StageError, "case coverage"):
            run_stage(self.plan, {**self.capture, "cases": {}})
        with self.assertRaisesRegex(StageError, "MTU path coverage"):
            run_stage(self.plan, {**self.capture, "mtu": {}})
        partial = copy.deepcopy(self.plan)
        partial["cases"] = {key: value for key, value in partial["cases"].items() if value["region"] == "west"}
        with self.assertRaisesRegex(StageError, "missing region or case kind"):
            run_stage(partial, self.capture)
        self.capture["cases"]["east-relay"]["pairs"].clear()
        with self.assertRaisesRegex(StageError, "viewer pair coverage"):
            run_stage(self.plan, self.capture)

    def test_substituted_viewer_source_path_stamp_and_event(self):
        original = self.stream()["samples"][0].copy()
        for field, value, diagnosis in (("viewer", "west-other", "substituted source/viewer"),
                                        ("source", "other-camera", "substituted source/viewer"),
                                        ("path", "west-recovered", "substituted sample path"),
                                        ("stamp", 0, "stamp: integer"),
                                        ("captured_ms", 99, "different capture times")):
            with self.subTest(field=field):
                self.stream()["samples"][0] = {**original, field: value}
                with self.assertRaisesRegex(StageError, diagnosis):
                    run_stage(self.plan, self.capture)
        self.stream()["samples"][0] = original
        self.stream()["samples"][1]["stamp"] = original["stamp"]
        with self.assertRaisesRegex(StageError, "stamp: integer"):
            run_stage(self.plan, self.capture)
        self.stream()["samples"][1]["stamp"] += 1
        self.capture["cases"]["west-relay"]["event"]["target"] = "east-relay"
        with self.assertRaisesRegex(StageError, "substituted event target"):
            run_stage(self.plan, self.capture)

    def test_receipt_is_not_its_own_trust_anchor(self):
        expected = digest(self.capture)
        receipt = run_stage(self.plan, self.capture)
        changed = {**receipt, "result": "measured_passed"}
        with self.assertRaisesRegex(StageError, "substituted or truncated receipt"):
            check_receipt(self.plan, changed, expected_capture_sha256=expected)
        changed = copy.deepcopy(receipt)
        del changed["cases"]["east-host"]
        with self.assertRaisesRegex(StageError, "truncated receipt"):
            check_receipt(self.plan, changed, expected_capture_sha256=expected)
        self.stream()["samples"].pop()  # Structurally valid, but no longer the pinned trace.
        replacement = run_stage(self.plan, self.capture)
        with self.assertRaisesRegex(StageError, "substituted capture digest"):
            check_receipt(self.plan, replacement, expected_capture_sha256=expected)

    def test_failed_censored_and_missing_views_are_retained_not_dropped(self):
        for case, leg, until in (("west-relay", "routed", 2200), ("east-host", "routed", 1000),
                                 ("east-host", "direct", None)):
            stream = self.stream(case, leg)
            stream["observed_until_ms"] = until
            stream["samples"] = [sample for sample in stream["samples"]
                                 if until is not None and sample["decoded_ms"] < 1000]
        receipt = run_stage(self.plan, self.capture)
        self.assertEqual(receipt["result"], "rehearsed")
        self.assertFalse(receipt["stage_checks_passed"])
        relay = receipt["cases"]["west-relay"]
        self.assertEqual(relay["viewers"]["pair"]["post_paired_stamps"], 0)
        self.assertEqual(relay["counts"], {"observed": 2, "censored": 0, "missing": 0})
        distribution = relay["distributions"]["routed_first_ms"]
        self.assertEqual((distribution["count"], distribution["unknown"], distribution["p99_upper_ms"]), (1, 1, None))
        self.assertEqual(receipt["cases"]["east-host"]["counts"], {"observed": 0, "censored": 1, "missing": 1})
        retained = receipt["capture"]["cases"]["west-relay"]["pairs"]["pair"]["routed"]
        self.assertEqual(len(retained["samples"]), 5)

    def test_reached_objectives_and_distinct_failures(self):
        # One ms more uncertainty alone moves the forwarding upper bound past 5 ms.
        self.plan["clock"]["error_ms"] = 2
        self.capture["plan_sha256"] = digest(self.plan)
        receipt = run_stage(self.plan, self.capture)
        self.assertFalse(receipt["cases"]["west-cold"]["passed"])
        self.assertEqual(receipt["cases"]["west-cold"]["viewers"]["pair"]["paired_forwarding_upper_ms"], 9)
        self.plan["clock"]["error_ms"] = 1
        self.capture["plan_sha256"] = digest(self.plan)
        self.capture["cases"]["east-region"]["event"]["observed"] = False
        self.capture["cases"]["west-rollout"]["rollout_completed_ms"] = 2100
        samples = self.stream("east-rollout")["samples"]
        self.stream("east-rollout")["samples"] = [sample for sample in samples if sample["captured_ms"] != 1100]
        # The ramp timed out, the capacity failure is censored, and a wire-size probe lost a packet.
        for i, point in enumerate(("ramp", "passing", "failing")):
            self.capture["capacity"][point]["at_ms"] = 60050 + i
        self.capture["capacity"]["failing"]["buckets"]["west"].update(refused=0, censored=1)
        self.capture["mtu"]["east-recovered"]["received"] = 2
        receipt = run_stage(self.plan, self.capture)
        self.assertTrue(receipt["cases"]["west-region"]["passed"])
        self.assertFalse(receipt["cases"]["east-region"]["passed"])
        self.assertEqual(receipt["cases"]["west-rollout"]["viewers"]["pair"]["post_rollout_paired_stamps"], 0)
        self.assertEqual(receipt["cases"]["east-rollout"]["viewers"]["pair"]["routed_peak_gap_upper_ms"], 402)
        self.assertFalse(receipt["cases"]["east-rollout"]["passed"])
        self.assertFalse(receipt["cases"]["west-rollout"]["passed"])
        self.assertFalse(receipt["capacity"]["passed"])
        self.assertIsNone(receipt["capacity"]["headroom_ratio"])
        self.assertEqual(receipt["capacity"]["ramp_upper_ms"], 60002)
        self.assertFalse(receipt["mtu"]["east-recovered"]["passed"])

    def test_clock_bound_can_make_an_observed_recovery_late(self):
        stream = self.stream()
        early = [s for s in stream["samples"] if s["captured_ms"] < 1000]
        late = [s for s in stream["samples"] if s["captured_ms"] >= 1000][:2]
        for sample, at in zip(late, (1999, 2001), strict=True):
            sample["decoded_ms"] = at
        stream["samples"] = [*early, *late]
        relay = run_stage(self.plan, self.capture)["cases"]["west-relay"]
        self.assertTrue(relay["viewers"]["pair"]["usable"])
        self.assertEqual(relay["distributions"]["routed_first_ms"]["p99_upper_ms"], 1001)
        self.assertFalse(relay["passed"])
        print("Negative control reached: two fresh pairs, but uncertainty puts relay p99 at 1001 ms.")

    def test_measured_protocol_needs_independent_binding_and_full_target(self):
        self.plan["mode"] = "measured"
        with self.assertRaisesRegex(StageError, "environment scope"):
            run_stage(self.plan, self.capture)
        self.plan["environment"] = {"id": "example-not-observed", "scope": "fleet"}
        with self.assertRaisesRegex(StageError, "100000 viewers"):
            run_stage(self.plan, self.capture)
        expand_measured_fixture(self.plan, self.capture)
        with self.assertRaisesRegex(StageError, "independent capture digest"):
            run_stage(self.plan, self.capture)
        receipt = run_stage(self.plan, self.capture, expected_capture_sha256=digest(self.capture))
        self.assertEqual(receipt["result"], "measured_passed")
        self.stream()["samples"].clear()
        receipt = run_stage(self.plan, self.capture, expected_capture_sha256=digest(self.capture))
        self.assertEqual(receipt["result"], "measured_failed")
        self.assertEqual(check_receipt(self.plan, receipt, expected_capture_sha256=digest(self.capture)), receipt)

    def test_strict_json_and_count_validation(self):
        for data in ('{"size":1,"size":2}', '[NaN]', '[1.0]', '{"object":'):
            with self.subTest(data=data), self.assertRaises(StageError):
                load_json(data)
        self.capture["capacity"]["passing"]["buckets"]["east"]["missing"] = True
        with self.assertRaisesRegex(StageError, "capacity missing: integer"):
            run_stage(self.plan, self.capture)
        self.capture["capacity"]["passing"]["buckets"]["east"]["missing"] = 1
        with self.assertRaisesRegex(StageError, "counts do not reconcile"):
            run_stage(self.plan, self.capture)


if __name__ == "__main__":
    unittest.main()
