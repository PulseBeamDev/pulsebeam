"""Classify pinned regional evidence without provisioning or publishing.

The candidate, stage plan and expected evidence digests must come from the
caller's independent, trusted records, not from the report being checked.
For a measured stage that includes authenticating the collector and environment.
"""

import argparse
import hashlib
import json
import re
from pathlib import Path

from regional_stage import StageError, check_receipt, digest, load_json

REPORT_SCHEMA = "pulsebeam.regional-qualification.v1"
LOCAL_SCOPE = "installed local Linux x86_64 loopback only"
LOCAL_OUTCOME = "interrupted_then_reacquired"
CANDIDATE_FIELDS = ("target", "archive_sha256", "binary_sha256")


def _require(condition, reason):
    if not condition:
        raise StageError(reason)


def _sha256(value):
    return isinstance(value, str) and re.fullmatch(r"[a-f0-9]{64}", value) is not None


def _validate_candidate(candidate):
    _require(isinstance(candidate, dict) and candidate.keys() == set(CANDIDATE_FIELDS),
             "expected target and archive/binary identities")
    _require(isinstance(candidate["target"], str) and bool(candidate["target"])
             and all(_sha256(candidate[key]) for key in CANDIDATE_FIELDS[1:]),
             "invalid candidate identity")


def _installed_recovery(candidate, data, expected_sha256):
    # Bind the original artifact bytes. Installed output includes elapsed seconds
    # as a float, unlike the integer-only stage capture format.
    _require(_sha256(expected_sha256) and hashlib.sha256(data).hexdigest() == expected_sha256,
             "installed receipt does not match its independent digest")
    try:
        receipt = json.loads(data)
        _require(all(receipt[key] == candidate[key] for key in CANDIDATE_FIELDS),
                 "installed receipt is for another candidate")
        local = receipt["installed_recovery"]
        _require(candidate["target"] == "x86_64-unknown-linux-gnu" and receipt["regional_media"] == "passed"
                 and local["scope"] == LOCAL_SCOPE and local["outcome"] == LOCAL_OUTCOME,
                 "not a qualifying installed loopback recovery receipt")
        topology = local["topology"]
        origin, relay, affected, direct = (topology[key] for key in ("origin", "relay", "affected", "direct"))
        _require(len({origin, relay, affected, direct}) == 4
                 and topology["routed_path"] == [origin, relay, affected]
                 and topology["direct_path"] == [origin, direct]
                 and topology["alternate_routed_path"] is False, "installed topology does not match active cut")
        restart, media = local["relay_restart"], local["media"]
        _require(restart["recovered_generation"] == restart["prior_generation"] + 1
                 and 0 <= restart["stopped_ms"] <= restart["restart_requested_ms"] < restart["qualified_ms"],
                 "installed receipt lacks a qualified next relay boot")
        floor = media["stamp"]["restored_bit"]
        _require(floor == 1 << 15 and 0 <= media["direct_peak_gap_ms"] <= 750
                 and media["routed_decode_gap_ms"] >= 1000, "installed receipt lacks the recovery bounds")
        before = {(frame["stamp"], frame["source_track"]) for frame in media["direct"] if frame["stamp"] < floor}
        after = {(frame["stamp"], frame["source_track"]) for frame in media["direct"] if frame["stamp"] >= floor}
        paired_before = {f["source_track"] for f in media["routed"] if (f["stamp"], f["source_track"]) in before}
        paired_after = [f for f in media["routed"] if (f["stamp"], f["source_track"]) in after
                        and f["source_track"] in paired_before and f["at_ms"] >= media["interruption_observed_ms"]]
        _require(len({f["stamp"] for f in paired_after}) >= 5
                 and paired_after[-1]["at_ms"] - paired_after[0]["at_ms"] >= 400,
                 "installed receipt lacks sustained, paired post-cut decode")
    except (KeyError, TypeError, ValueError, OverflowError) as error:
        if isinstance(error, StageError):
            raise
        raise StageError("invalid installed recovery receipt") from error
    return {"result": "locally_measured", "scope": local["scope"], "outcome": local["outcome"],
            "receipt_sha256": expected_sha256}


def qualify(candidate, *, installed_data=None, installed_sha256=None, stage_plan=None,
            stage_receipt=None, capture_sha256=None):
    """Derive the report from independently bound evidence, not claimed status."""
    _validate_candidate(candidate)
    installed = {"result": "unmeasured"}
    if installed_data is not None or installed_sha256 is not None:
        _require(isinstance(installed_data, bytes), "installed receipt is missing")
        installed = _installed_recovery(candidate, installed_data, installed_sha256)
    stage = {"result": "unmeasured"}
    if any(value is not None for value in (stage_plan, stage_receipt, capture_sha256)):
        _require(isinstance(stage_plan, dict) and stage_plan.get("candidate") == candidate,
                 "expected stage plan is missing or for another candidate")
        checked = check_receipt(stage_plan, stage_receipt, expected_capture_sha256=capture_sha256)
        stage = {key: checked[key] for key in ("result", "run_id", "environment", "plan_sha256", "capture_sha256")}
    return {"schema": REPORT_SCHEMA, "candidate": dict(candidate), "installed_recovery": installed,
            "stage": stage, "fleet_qualified": stage["result"] == "measured_passed"}


def check_report(report, candidate, **evidence):
    rebuilt = qualify(candidate, **evidence)
    _require(digest(report) == digest(rebuilt), "reported qualification is not supported by the pinned evidence")
    return rebuilt


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate", required=True, type=Path, help="independently pinned candidate JSON")
    parser.add_argument("--installed-receipt", type=Path)
    parser.add_argument("--installed-sha256")
    parser.add_argument("--stage-plan", type=Path, help="independently pinned stage plan JSON")
    parser.add_argument("--stage-receipt", type=Path)
    parser.add_argument("--capture-sha256", help="independently authenticated collector capture digest")
    parser.add_argument("--check-report", type=Path)
    args = parser.parse_args()
    try:
        candidate = load_json(args.candidate.read_bytes())
        evidence = dict(installed_data=args.installed_receipt.read_bytes() if args.installed_receipt else None,
                        installed_sha256=args.installed_sha256,
                        stage_plan=load_json(args.stage_plan.read_bytes()) if args.stage_plan else None,
                        stage_receipt=load_json(args.stage_receipt.read_bytes()) if args.stage_receipt else None,
                        capture_sha256=args.capture_sha256)
        report = (check_report(load_json(args.check_report.read_bytes()), candidate, **evidence)
                  if args.check_report else qualify(candidate, **evidence))
    except (OSError, StageError) as error:
        parser.exit(1, f"regional qualification: {error}\n")
    print(json.dumps(report, indent=2, sort_keys=True))


if __name__ == "__main__":
    main()
