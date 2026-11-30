"""Offline regional-stage v1 protocol. No collection, provisioning or publication.

The caller pins a plan (including a unique run_id) independently of the receipt.
For measured mode it also authenticates the collector, candidate and environment
before supplying an expected capture digest. A digest is a binding, not provenance.
Each plan declares a case roster per region and event kind. Its direct controls
are independent recipients of the same stamped source, expected to remain
reachable during a cut. An unverified control cannot exclude a failed viewer.
Each stream retains decodes from case start through observed_until_ms (null when
missing). All case times are relative milliseconds in one declared clock domain.
The clock error is a per-timestamp absolute bound, not statistical confidence.
Quantiles are empirical nearest ranks over the declared viewer-pair cohort, not
fleet estimates. Capacity counts are a separate collector census at exact test
points, under an unchanged workload mix; neither headroom nor MTU extrapolates.
See regional_stage_contract.controlled_inputs for a complete v1 input example.
"""

import hashlib
import json
import re
from fractions import Fraction

PLAN_SCHEMA = "pulsebeam.regional-stage.plan.v1"
CAPTURE_SCHEMA = "pulsebeam.regional-stage.capture.v1"
RECEIPT_SCHEMA = "pulsebeam.regional-stage.receipt.v1"

_RECOVERY_MS = {"path": 1_000, "relay": 1_000, "host": 2_000, "region": 5_000}
_FIRST_MS = 1_000
_FORWARDING_MS = 5
_RAMP_MS = 60_000
_RAMP_VIEWERS = 100_000
_ROLLOUT_MS = 3_600_000
_KINDS = {"cold", "rollout", *_RECOVERY_MS}
_MAX_INT = (1 << 63) - 1


class StageError(ValueError):
    """Malformed, incomplete or incorrectly bound stage evidence."""


def _require(condition, field):
    if not condition:
        raise StageError(field)


def _fields(value, keys, field):
    keys = keys.split() if isinstance(keys, str) else keys
    _require(type(value) is dict and value.keys() == set(keys), f"{field}: unexpected/missing fields")


def _uint(value, field, low=0, high=_MAX_INT):
    _require(type(value) is int and low <= value <= high, f"{field}: integer outside [{low}, {high}]")
    return value


def _id(value, field):
    _require(type(value) is str and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}", value),
             f"{field}: invalid identifier")
    return value


def _hash(value, field):
    _require(type(value) is str and re.fullmatch(r"[a-f0-9]{64}", value), f"{field}: invalid SHA-256")


def _registry(value, field):
    _require(type(value) is dict and value, f"{field}: empty/invalid registry")
    for key in value:
        _id(key, field)
    return value


def _json(value):
    try:
        return json.dumps(value, allow_nan=False, ensure_ascii=True, sort_keys=True,
                          separators=(",", ":")).encode("ascii")
    except (TypeError, ValueError, RecursionError) as error:
        raise StageError("invalid JSON value") from error


def digest(value):
    """SHA-256 of canonical JSON (sorted keys, compact separators, ASCII escapes)."""
    return hashlib.sha256(_json(value)).hexdigest()


def load_json(data):
    """Parse protocol JSON without accepting duplicate names or non-integers."""
    def object_pairs(pairs):
        result = dict(pairs)
        _require(len(result) == len(pairs), "duplicate JSON member")
        return result

    def non_integer(value):
        raise StageError(f"non-integer JSON number: {value}")

    try:
        return json.loads(data, object_pairs_hook=object_pairs, parse_constant=non_integer,
                          parse_float=non_integer)
    except (ValueError, RecursionError) as error:
        if isinstance(error, StageError):
            raise
        raise StageError("invalid stage JSON") from error


def _plan(plan):
    _fields(plan, "schema candidate run_id mode environment topology clock max_decode_gap_ms "
                  "cases capacity mtu_probe_count", "plan")
    _require(plan["schema"] == PLAN_SCHEMA, "plan schema")
    _id(plan["run_id"], "run_id")
    candidate = plan["candidate"]
    _fields(candidate, "target archive_sha256 binary_sha256", "candidate")
    _id(candidate["target"], "candidate target")
    for key in ("archive_sha256", "binary_sha256"):
        _hash(candidate[key], key)
    _require(plan["mode"] in ("rehearsal", "measured"), "stage mode")
    environment = plan["environment"]
    _fields(environment, "id scope", "environment")
    _id(environment["id"], "environment id")
    _require(environment["scope"] == ("fleet" if plan["mode"] == "measured" else "controlled_local"),
             "environment scope does not match stage mode")
    clock = plan["clock"]
    _fields(clock, "domain error_ms", "clock")
    _id(clock["domain"], "clock domain")
    error = _uint(clock["error_ms"], "clock error_ms")
    gap = _uint(plan["max_decode_gap_ms"], "max_decode_gap_ms", 1, _FIRST_MS)
    _require(2 * error < gap, "clock uncertainty consumes decode gap budget")

    topology = plan["topology"]
    _fields(topology, "nodes paths", "topology")
    nodes = _registry(topology["nodes"], "nodes")  # node ID -> region ID
    regions = {_id(region, "node region") for region in nodes.values()}
    _require(len(regions) >= 2, "regional stage needs multiple regions")
    paths = _registry(topology["paths"], "paths")
    for path in paths.values():
        _fields(path, "nodes mtu_bytes", "path")
        chain = path["nodes"]
        _require(type(chain) is list and len(chain) >= 2, "path node chain")
        for node in chain:
            _require(_id(node, "path node") in nodes, "unknown path node")
        _require(len(set(chain)) == len(chain), "repeated path node")
        _uint(path["mtu_bytes"], "path MTU bytes", 1, 65_535)
    _uint(plan["mtu_probe_count"], "mtu_probe_count", 2)

    coverage = set()
    for case in _registry(plan["cases"], "cases").values():
        _fields(case, "region kind fault event_ms end_ms pairs", "case")
        kind = _id(case["kind"], "case kind")
        region = _id(case["region"], "case region")
        _require(kind in _KINDS and region in regions, "unknown case kind or region")
        coverage.add((region, kind))
        event = _uint(case["event_ms"], "event_ms")
        end = _uint(case["end_ms"], "end_ms", event + (2 * error + 1))
        if kind == "cold":
            _require(event == 0 and case["fault"] is None, "cold case must start at zero with no fault")
        else:
            _require(event > 2 * error, "case lacks pre-event window")
        if kind != "rollout":
            _require(end - event >= _RECOVERY_MS.get(kind, _FIRST_MS), "case window shorter than objective")
        receivers = set()
        for pair in _registry(case["pairs"], "case viewer pairs").values():
            _fields(pair, "source routed_viewer direct_viewer routed_path recovered_path direct_path", "pair")
            _id(pair["source"], "pair stamped source")
            for leg in ("routed_viewer", "direct_viewer"):
                viewer = _id(pair[leg], leg)
                _require(viewer not in receivers, "repeated case receiver")
                receivers.add(viewer)
            for leg in ("routed_path", "recovered_path", "direct_path"):
                _require(_id(pair[leg], leg) in paths, "unknown paired path")
            routed, recovered, direct = (paths[pair[key]]["nodes"] for key in
                                         ("routed_path", "recovered_path", "direct_path"))
            _require(routed[0] == direct[0] == recovered[0] and len(direct) == 2
                     and len(routed) >= 3 and len(recovered) >= 3
                     and direct[-1] not in (*routed, *recovered), "not independent same-origin paths")
            if kind in ("cold", "rollout"):
                _require(pair["routed_path"] == pair["recovered_path"], "unexpected path change")
            if kind == "cold":
                _require(nodes[routed[-1]] == region, "cold receiver outside case region")
            else:
                fault = _id(case["fault"], "event target")
                if kind in ("region", "rollout"):
                    _require(fault == region and region in (nodes[node] for node in routed[1:])
                             and all(nodes[node] != region for node in direct), "invalid regional event scope")
                elif kind == "path":
                    _require(fault == pair["routed_path"] and any(nodes[n] == region for n in routed[1:]),
                             "invalid path event scope")
                else:
                    affected = routed[1:-1] if kind == "relay" else routed[-1:]
                    _require(fault in affected and nodes[fault] == region and fault not in direct,
                             "invalid relay/host event scope")
    _require(coverage == {(region, kind) for region in regions for kind in _KINDS},
             "missing region or case kind")

    capacity = plan["capacity"]
    _fields(capacity, "mix target_units passing_units failing_units", "capacity plan")
    mix_regions = set()
    for entry in _registry(capacity["mix"], "capacity mix").values():
        _fields(entry, "region path codec room_viewers rooms_per_unit", "mix bucket")
        region = _id(entry["region"], "mix region")
        path = _id(entry["path"], "mix path")
        _require(region in regions and path in paths and nodes[paths[path]["nodes"][-1]] == region,
                 "unknown/mismatched mix region or path")
        mix_regions.add(region)
        _id(entry["codec"], "mix codec")
        _uint(entry["room_viewers"], "mix room_viewers", 1)
        _uint(entry["rooms_per_unit"], "mix rooms_per_unit", 1)
    _require(mix_regions == regions, "capacity mix omits a region")
    target = _uint(capacity["target_units"], "capacity target units", 1)
    passing = _uint(capacity["passing_units"], "capacity passing units", target)
    failing = _uint(capacity["failing_units"], "capacity failing units", passing + 1)
    unit = sum(bucket["room_viewers"] * bucket["rooms_per_unit"] for bucket in capacity["mix"].values())
    _require(unit * failing <= _MAX_INT, "capacity mix too large")
    _require(plan["mode"] == "rehearsal" or unit * target == _RAMP_VIEWERS,
             "measured capacity plan must ramp to 100000 viewers")


def _stream(stream, pair, leg, paths, event, end, error, publisher):
    _fields(stream, "observed_until_ms samples", "viewer stream")
    until = stream["observed_until_ms"]
    samples = stream["samples"]
    _require(type(samples) is list, "viewer samples")
    if until is None:
        _require(not samples, "missing viewer has samples")
        return [], "missing"
    _uint(until, "viewer observed_until_ms", 0, end)
    last_stamp, last_capture, last_decode = 0, -1, -1
    for sample in samples:
        _fields(sample, "viewer source stamp path captured_ms ingress_ms egress_ms decoded_ms", "sample")
        _require(sample["viewer"] == pair[f"{leg}_viewer"] and sample["source"] == pair["source"],
                 "substituted source/viewer")
        stamp = _uint(sample["stamp"], "stamp", last_stamp + 1)
        captured = _uint(sample["captured_ms"], "captured_ms", last_capture + 1, until)
        ingress = _uint(sample["ingress_ms"], "ingress_ms", max(0, captured - 2 * error), until)
        egress = _uint(sample["egress_ms"], "egress_ms", max(0, captured - 2 * error, ingress - 2 * error), until)
        decoded = _uint(sample["decoded_ms"], "decoded_ms",
                        max(0, last_decode, captured - 2 * error, egress - 2 * error), until)
        path = paths[captured >= event]
        _require(sample["path"] == path, "substituted sample path")
        known = publisher.setdefault((pair["source"], stamp), captured)
        _require(known == captured, "paired stamp has different capture times")
        last_stamp, last_capture, last_decode = stamp, captured, decoded
    return samples, "observed" if until == end else "censored"


def _gap(samples, start, end, margin):
    decodes = [s["decoded_ms"] for s in samples]
    left = max((time for time in decodes if time < start), default=start)
    times = [left, *(time for time in decodes if time >= start), end]
    return max(b - a for a, b in zip(times, times[1:])) + margin


def _distribution(values):
    # Unknown outcomes occupy the worst ranks. None at a quantile is not a latency.
    finite = sorted(value for value in values if value is not None)
    result = {"count": len(values), "finite": len(finite), "unknown": len(values) - len(finite)}
    for name, numerator, denominator in (("p99", 99, 100), ("p99_9", 999, 1000)):
        rank = (len(values) * numerator + denominator - 1) // denominator
        result[f"{name}_rank"] = rank
        result[f"{name}_upper_ms"] = finite[rank - 1] if 0 < rank <= len(finite) else None
    return result


def _meets(distribution, budget):
    value = distribution["p99_upper_ms"]
    return value is not None and value <= budget


def _case(case, evidence, margin, gap):
    _fields(evidence, "event rollout_completed_ms pairs", "case evidence")
    event, end, kind = case["event_ms"], case["end_ms"], case["kind"]
    marker = evidence["event"]
    _fields(marker, "kind target at_ms observed", "event marker")
    _require(_uint(marker["at_ms"], "case event_ms") == event, "stale event time")
    _require(marker["kind"] == kind and marker["target"] == case["fault"], "substituted event target")
    _require(type(marker["observed"]) is bool, "event observation must be boolean")
    completed = evidence["rollout_completed_ms"]
    if kind == "rollout" and completed is not None:
        _uint(completed, "rollout completion", event, end)
    else:
        _require(completed is None, "unexpected rollout marker")
    _fields(evidence["pairs"], case["pairs"], "viewer pair coverage")
    views = {}
    publisher = {}
    metrics = {"routed_first_ms": [], "direct_first_ms": [], "paired_first_delta_ms": [], "added_forwarding_ms": []}
    for pair_id, pair in case["pairs"].items():
        streams = evidence["pairs"][pair_id]
        _fields(streams, "routed direct", "pair streams")
        routed, routed_state = _stream(streams["routed"], pair, "routed",
                                       (pair["routed_path"], pair["recovered_path"]), event, end,
                                       margin // 2, publisher)
        direct, direct_state = _stream(streams["direct"], pair, "direct", (pair["direct_path"],) * 2,
                                       event, end, margin // 2, publisher)
        def before(samples):
            return {s["stamp"]: s["decoded_ms"] for s in samples
                    if max(s["captured_ms"], s["decoded_ms"]) + margin < event}

        pre_r, pre_d = before(routed), before(direct)
        pre_count = len(pre_r.keys() & pre_d.keys())
        def fresh(samples):
            return [s for s in samples if s["captured_ms"] > event + margin and s["decoded_ms"] >= event]

        post_r, post_d = fresh(routed), fresh(direct)
        post_direct = {s["stamp"]: s for s in post_d}
        paired = [(s, post_direct[s["stamp"]]) for s in post_r if s["stamp"] in post_direct]
        # A single matching frame is not evidence of progressing fresh output.
        advancing = len(paired) >= 2
        after_rollout = (sum(r["captured_ms"] > completed + margin for r, _ in paired)
                         if completed is not None else None)
        pre_active = kind == "cold" or (
            pre_count >= 2 and all(event - max(pre.values()) + margin <= gap for pre in (pre_r, pre_d)))
        control_gap = _gap(direct, event, end, margin) if direct_state == "observed" else None
        control = kind == "cold" or (control_gap is not None and control_gap <= gap)
        routed_gap = _gap(routed, event, end, margin) if routed_state == "observed" else None
        complete = routed_state == direct_state == "observed"
        usable = marker["observed"] and complete and pre_active and advancing and control
        first_r = post_r[0]["decoded_ms"] - event + margin if post_r else None
        first_d = post_d[0]["decoded_ms"] - event + margin if post_d else None
        first_delta = first_r - first_d + margin if first_r is not None and first_d is not None else None
        # Each within-path interval has 2e uncertainty; comparing two adds 4e.
        forwarding = max((max(0, r["egress_ms"] - r["ingress_ms"] + margin)
                          - max(0, d["egress_ms"] - d["ingress_ms"] - margin)
                          for r, d in paired), default=None)
        for key, value in zip(metrics, (first_r, first_d, first_delta, forwarding), strict=True):
            metrics[key].append(value if usable else None)
        views[pair_id] = {
            "routed_state": routed_state, "direct_state": direct_state,
            "routed_samples": len(routed), "direct_samples": len(direct),
            "pre_paired_stamps": pre_count, "post_paired_stamps": len(paired),
            "post_rollout_paired_stamps": after_rollout,
            "routed_first_upper_ms": first_r, "direct_first_upper_ms": first_d, "paired_first_delta_upper_ms": first_delta,
            "routed_peak_gap_upper_ms": routed_gap, "direct_peak_gap_upper_ms": control_gap,
            "paired_forwarding_upper_ms": forwarding, "usable": usable,
        }
    last_capture = {}
    for (source, _), captured in sorted(publisher.items()):
        _require(captured > last_capture.get(source, -1), "source stamps do not advance with capture time")
        last_capture[source] = captured
    distributions = {key: _distribution(values) for key, values in metrics.items()}
    rollout_ms = None if completed is None else completed - event + margin
    budget = _RECOVERY_MS.get(kind, _FIRST_MS)
    first_met = kind == "rollout" or _meets(distributions["routed_first_ms"], budget)
    # The five-ms target is a bound on observed paired forwarding, not a tail percentile.
    forwarding_met = all(v["usable"] and v["paired_forwarding_upper_ms"] <= _FORWARDING_MS for v in views.values())
    rollout_met = kind != "rollout" or (rollout_ms is not None and rollout_ms <= _ROLLOUT_MS and
                                       all(v["post_rollout_paired_stamps"] >= 2 and
                                           v["routed_peak_gap_upper_ms"] is not None and
                                           v["routed_peak_gap_upper_ms"] <= gap for v in views.values()))
    return {
        "region": case["region"], "kind": kind, "viewers": views,
        "counts": {state: sum(v[f"{leg}_state"] == state for v in views.values() for leg in ("routed", "direct"))
                   for state in ("observed", "censored", "missing")},
        "distributions": distributions, "rollout_upper_ms": rollout_ms,
        "passed": first_met and forwarding_met and rollout_met,
    }


def _capacity(plan, observed, margin):
    _fields(observed, "start_ms initial_viewers ramp passing failing", "capacity evidence")
    start = _uint(observed["start_ms"], "capacity start_ms")
    _uint(observed["initial_viewers"], "capacity initial_viewers", 0, 0)
    mix = plan["mix"]
    points = {}
    previous = start
    for name, units in (("ramp", plan["target_units"]), ("passing", plan["passing_units"]),
                        ("failing", plan["failing_units"])):
        point = observed[name]
        _fields(point, "at_ms buckets", "capacity point")
        time = _uint(point["at_ms"], "capacity point time", previous + 1)
        previous = time
        _fields(point["buckets"], mix, "capacity bucket coverage")
        totals = dict(offered=0, decoding=0, refused=0, not_decoding=0, censored=0, missing=0)
        for bucket, profile in mix.items():
            counts = point["buckets"][bucket]
            _fields(counts, totals, "capacity counts")
            offered = units * profile["room_viewers"] * profile["rooms_per_unit"]
            for key in totals:
                totals[key] += _uint(counts[key], f"capacity {key}", 0, offered)
            _require(counts["offered"] == offered == sum(counts[k] for k in totals if k != "offered"),
                     "capacity counts do not reconcile with planned mix")
        points[name] = {"at_ms": time, **totals}
    ramp, passing, failing = (points[name] for name in ("ramp", "passing", "failing"))
    ramp_ms = ramp["at_ms"] - start + margin
    ramp_met = ramp["decoding"] == ramp["offered"] and ramp_ms <= _RAMP_MS
    bracketed = (passing["decoding"] == passing["offered"] and failing["refused"] + failing["not_decoding"] > 0
                 and failing["censored"] == failing["missing"] == 0)
    target = ramp["offered"]
    return {"points": points, "mix": mix, "ramp_upper_ms": ramp_ms,
            "headroom_viewers": passing["decoding"] - target if bracketed else None,
            "headroom_ratio": str(Fraction(passing["decoding"] - target, target)) if bracketed else None,
            "tested_failing_viewers": failing["offered"] if bracketed else None,
            "passed": ramp_met and bracketed}


def run_stage(plan, capture, *, expected_capture_sha256=None):
    """Evaluate pinned JSON-shaped inputs and return a self-contained receipt.

    Malformed coverage is rejected; complete failure observations yield a receipt.
    expected_capture_sha256 is mandatory for measured mode, and when supplied it
    must come from outside the receipt. The runner never confers fleet authority.
    """
    _plan(plan)
    plan_hash = digest(plan)
    _fields(capture, "schema plan_sha256 cases capacity mtu", "capture")
    _require(capture["schema"] == CAPTURE_SCHEMA, "capture schema")
    _require(capture["plan_sha256"] == plan_hash, "capture is for a different plan/candidate/run")
    _fields(capture["cases"], plan["cases"], "case coverage")
    _fields(capture["mtu"], plan["topology"]["paths"], "MTU path coverage")
    capture_hash = digest(capture)
    if expected_capture_sha256 is not None or plan["mode"] == "measured":
        _hash(expected_capture_sha256, "independent capture digest")
        _require(capture_hash == expected_capture_sha256, "substituted capture digest")
    margin = 2 * plan["clock"]["error_ms"]
    cases = {key: _case(case, capture["cases"][key], margin, plan["max_decode_gap_ms"])
             for key, case in plan["cases"].items()}
    capacity = _capacity(plan["capacity"], capture["capacity"], margin)
    mtu = {}
    for key, path in plan["topology"]["paths"].items():
        probe = capture["mtu"][key]
        _fields(probe, "packet_bytes sent received", "MTU probe")
        size = _uint(probe["packet_bytes"], "MTU packet bytes")
        sent = _uint(probe["sent"], "MTU sent probes")
        _require(size == path["mtu_bytes"] and sent == plan["mtu_probe_count"], "substituted MTU probe")
        received = _uint(probe["received"], "MTU received probes", 0, sent)
        mtu[key] = {**probe, "passed": sent == received}
    passed = all(case["passed"] for case in cases.values()) and capacity["passed"] and all(
        probe["passed"] for probe in mtu.values())
    receipt = {
        "schema": RECEIPT_SCHEMA, "plan_sha256": plan_hash, "capture_sha256": capture_hash,
        "candidate": plan["candidate"], "run_id": plan["run_id"], "environment": plan["environment"],
        "result": "rehearsed" if plan["mode"] == "rehearsal" else ("measured_passed" if passed else "measured_failed"),
        "stage_checks_passed": passed, "capture": capture, "cases": cases, "capacity": capacity, "mtu": mtu,
        "clock": plan["clock"], "max_decode_gap_ms": plan["max_decode_gap_ms"],
        "objectives": {"first_fresh_p99_ms": _FIRST_MS, "added_forwarding_ms": _FORWARDING_MS,
                       "provisional_recovery_p99_ms": _RECOVERY_MS, "ramp_ms": _RAMP_MS,
                       "ramp_viewers": _RAMP_VIEWERS, "rollout_ms_per_region": _ROLLOUT_MS},
        "not_exercised": ["smaller_tunnels", "packet_too_big", "mtu_blackholes", "one_million_tiny_rooms"],
    }
    # Return a detached JSON value, not references into caller data or constants.
    return load_json(_json(receipt))


def check_receipt(plan, receipt, *, expected_capture_sha256):
    """Recompute every claim from a pinned plan and independent capture digest."""
    _hash(expected_capture_sha256, "independent capture digest")
    _require(type(receipt) is dict and receipt.get("schema") == RECEIPT_SCHEMA and "capture" in receipt,
             "receipt schema or missing capture")
    rebuilt = run_stage(plan, receipt["capture"], expected_capture_sha256=expected_capture_sha256)
    _require(_json(receipt) == _json(rebuilt), "substituted or truncated receipt")
    return rebuilt
