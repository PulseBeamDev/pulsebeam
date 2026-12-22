#!/usr/bin/env python3
"""Expand and check the runtime qualification matrix and its fixture inputs."""

import argparse
import csv
from pathlib import Path


PATHS = ("same-worker", "cross-worker", "direct-lan", "direct-wan", "regional")
PROTECTION = "protected-base"
KEY = ("endpoint", "direction", "codec", "structure", "capability")
ENDPOINTS = {"native-rtc", "native-rtc-encoded-h264", "web-rtc", "lite", "rtc-wire", "whip", "whep"}
VIDEO = {"AV1", "H264", "VP8", "VP9"}
CORPUS_SELECTORS = {"other-corpus", "other-corpus+DD"}
QUALIFIED = {"qualified-encoded", "qualified-decoded", "qualified-displayed"}
STATUSES = {"-", "observed", "encoded", "warm", "partial", "gap", "blocked", "candidate", "rejected"} | QUALIFIED
WITNESS_FIELDS = (
    "predicate", "source_endpoint", "receiver_endpoint", "direction", "path", "grade",
    "codec", "structure", "admission", "startup", "protection", "fault",
)
SIM = "//crates/pulsebeam-simulator:media_fast"
CORPUS = "//crates/pulsebeam-testdata:corpus_inventory"
REPLAY = "//agents/pulsebeam-agent-core:codec_matrix"
CROSS_WORKER_TEMPORAL = "lite_temporal_targets_change_native_decode_cadence_across_workers"
PROOFS = {
    "local-h264": f"{SIM} filter=whole_source_fabric_h264_reaches_",
    "native-h264-temporal": f"{SIM} filters=dependency_descriptor_stream_is_forwarded_decodably_test,dependency_descriptor_stream_is_forwarded_decodably_across_workers_test",
    "native-h264-selectable": (
        "//crates/pulsebeam-simulator:endpoint_media_temporal_switch and "
        f"{SIM} filter=selected_fabric_temporal_dd_reaches_cross_worker_native_decoder "
        "(15 to 30 fps on the same receiver after settling)"
    ),
    "lite-vp8-temporal": f"{SIM} filters=lite_temporal_vp8_targets_change_native_decode_cadence,{CROSS_WORKER_TEMPORAL} (bounded reacquisition, not gapless)",
    "lite-h264-temporal": f"{SIM} filters=lite_temporal_h264_targets_change_native_decode_cadence,provisioned_wan_h264_temporal_targets_change_native_decode_cadence,{CROSS_WORKER_TEMPORAL} (bounded reacquisition, not gapless)",
    "native-av1": f"{SIM} filter=native_claims_h264_and_av1_senders_after_join",
    "av1-no-dd": f"{SIM} filters=native_state_av1_decodes_with_adopted_fid,provisioned_av1_warm_whole_without_dd",
    "av1-dd": f"{SIM} filters=native_state_av1_carries_dd_without_selection,provisioned_av1_warm_whole_with_dd",
    "vp9-lite-whole": f"{SIM} filter=lite_whole_vp9_preserves_encoded_units (DD-free local only)",
    "av1-lite-wan": f"{SIM} filter=provisioned_wan_av1_whole_preserves_encoded_units",
    "lite-vp9-key-picture": f"{SIM} filter=lite_key_picture_vp9_targets_decode_complete_pictures (projected markers and native spatial decode)",
    "lite-av1-spatial": f"{SIM} filter=lite_spatial_av1_targets_decode_complete_pictures (same worker and measured cross-worker)",
    "lite-av1-key-picture": f"{SIM} filter=lite_key_picture_av1_targets_decode_complete_pictures (projected markers and native spatial decode)",
    "lite-av1-temporal": f"{SIM} filters=lite_temporal_av1_targets_change_native_decode_cadence,{CROSS_WORKER_TEMPORAL} (explicit DD emission, bounded reacquisition)",
    "av1-rtc-to-lite-dd": f"{SIM} filter=lite_whole_stock_av1_with_dd_decodes (whole-source only; RTC ingress does not guarantee DD)",
    "vp8-lite-whole": f"{SIM} filter=lite_whole_vp8_preserves_encoded_units (DD-free local only)",
    "vp9": f"{SIM} filters=lite_spatial_vp9_native_receiver,provisioned_wan_vp9_dd_decodes_and_recovers_after_loss",
    "vp9-independent": f"{SIM} filter=lite_independent_vp9_targets_decode_and_switch_on_one_subscription",
    "vp9-temporal": f"{SIM} filters=lite_temporal_vp9_targets_change_native_decode_cadence,{CROSS_WORKER_TEMPORAL} (bounded reacquisition, not gapless)",
    "vp9-structure": f"{SIM} filter=lite_vp9_replaces_dependency_structure_on_one_binding (L1T2 to L1T3 at fixed target 1)",
    "browser": "//agents/pulsebeam-agent-web:web_runtime_browser native_platform_smoke (live-agent-contract and lite-agent-smoke)",
    "descriptor-h264": f"{SIM} filter=lite_descriptor_h264_preserves_selection_and_order",
    "h264-whole": f"{SIM} filters=provisioned_wan_h264_whole_preserves_encoded_units,lite_h264",
    "opus": f"{SIM} filters=lite_opus,lite_mixed,provisioned_wan_opus_repairs_exact_position; browser native_platform_smoke",
    "data": f"//crates/pulsebeam-simulator:mixed_topics, :regional_receipt_history; {SIM} filters=local_ordered_,provisioned_wan_,sibling_regions_share_a_wan_branch; browser native_platform_smoke",
    "rtc-admission": "//crates/pulsebeam:unit_tests control::rtp::policy (applied binding and publication check)",
    "rtc-deferred-modes": "//crates/pulsebeam:unit_tests native_publication_rejects_deferred_modes_without_redefining_negotiation (publication binding only)",
    "native-admission": "//agents/pulsebeam-agent-native:unit_tests native_source (source shape and codec validation)",
    "one-encoding": "cutover: public shape and raw RTC admission in //crates/pulsebeam:unit_tests and SDK owner gates",
    "codecs": f"codecs: {SIM}, {REPLAY} and browser owner smoke where applicable",
}


SIM_PACKAGE = "//crates/pulsebeam-simulator:"
REGIONAL_CASE = "tests::native_runtime::provisioned::"
NATIVE_CASE = "tests::native_state::"


def witness(cell, owner, case, minimum, *, source, receiver, codec, structure, capability,
            predicate="source-frames-decoded", grade="decoded", startup="warm",
            protection="none", fault="none"):
    path = {"direct-wan": "provisioned-wan", "protected-base": "regional"}.get(cell, cell)
    values = (predicate, source, receiver, "publish-to-subscribe", path, grade,
              codec, structure, "admitted", startup, protection, fault)
    return cell, SIM_PACKAGE + owner, case, minimum, capability, values


COLD_VP9 = tuple(
    witness("regional", "media_fast", REGIONAL_CASE + "regional_wan_vp9_remote_only_cold_start", 10,
            source="lite", receiver="rtc-wire", codec="vp9", structure="l3t1-dd", capability="selectable", startup=startup)
    for startup in ("cold-180p", "cold-180p-promoted-720p")
)
PROTECTED_H264 = tuple(
    witness("protected-base", "production_soak", REGIONAL_CASE + "regional::regional_h264_protected_" + name, 14,
            source="lite", receiver="native-rtc", codec="h264", structure="l1t3-dd", capability="selectable",
            predicate="source-base-pictures-decoded-on-time", protection="protected-base", fault=fault)
    for name, fault in (("playback_survives_abrupt_primary_loss", "abrupt-primary-loss"),
                        ("playback_survives_planned_primary_drain", "planned-primary-drain"))
)
LOCAL_H264 = tuple(
    witness(path, owner, NATIVE_CASE + "sdp::" + owner, 3,
            source="whip", receiver="whep", codec="h264", structure="l1t1", capability="whole")
    for path, owner in (("same-worker", "public_rtc_same_worker"), ("cross-worker", "public_rtc_cross_worker"))
)
REGIONAL_H264 = (
    witness("regional", "public_rtc_regional", REGIONAL_CASE + "public_rtc::public_rtc_regional", 1,
            source="whip", receiver="native-rtc", codec="h264", structure="l1t1", capability="whole"),
)
EXECUTED_WITNESSES = {
    "cold-regional-vp9": COLD_VP9,
    "protected-regional-h264": PROTECTED_H264,
    "wan-opus-exact-repair": (
        witness("direct-wan", "media_fast", REGIONAL_CASE + "provisioned_wan_opus_direct_repair_reaches_listener", 1,
                source="native-rtc", receiver="native-rtc", codec="opus", structure="stereo", capability="audio",
                predicate="exact-source-position-repaired", grade="encoded", fault="delayed-original-and-first-repair-loss"),
    ),
    "whep-opus-identified-pcm": tuple(
        witness(path, owner, NATIVE_CASE + "native_opus_resource_lifetime" + suffix, 36,
                source="rtc-wire", receiver="whep", codec="opus", structure="mono", capability="audio", predicate="source-pcm-identified")
        for path, owner, suffix in (("same-worker", "endpoint_media_opus_lifetime_same_worker", "_same_worker"),
                                     ("cross-worker", "endpoint_media_opus_lifetime", ""))
    ),
    "whip-opus-encoded": tuple(
        witness(path, owner, NATIVE_CASE + "sdp::" + owner, 5,
                source="whip", receiver="whep", codec="opus", structure="mono", capability="audio",
                predicate="source-frames-received", grade="encoded")
        for path, owner in (("same-worker", "public_rtc_same_worker"), ("cross-worker", "public_rtc_cross_worker"))
    ),
    "whip-h264": LOCAL_H264 + REGIONAL_H264,
    "whep-h264": LOCAL_H264,
    "regional-whip-h264": REGIONAL_H264,
}

INVENTORY_EVIDENCE = {
    "cold-regional-vp9": "vp9",
    "regional-whip-h264": "local-h264",
}


def require(condition, message):
    if not condition:
        raise ValueError(message)


def rows(path):
    with path.open(newline="", encoding="utf-8") as file:
        yield from csv.DictReader(file, delimiter="\t")


def directions(row):
    return ("publish", "receive") if row["direction"] == "both" else (row["direction"],)


def explicit_structures(contract_rows):
    explicit = {}
    for row in contract_rows:
        modes = set(row["structure"].split(","))
        if modes & CORPUS_SELECTORS:
            continue
        for endpoint in row["endpoint"].split(","):
            for direction in directions(row):
                for codec in row["codec"].split(","):
                    key = (endpoint, direction, codec, row["capability"])
                    explicit.setdefault(key, set()).update(modes)
    return explicit


def required_witnesses(contract):
    """Project executed claims only; inventory and rejected cells do not certify output."""
    required = {}
    used = set()
    for row in rows(contract):
        cells = {path: row[path] for path in (*PATHS, PROTECTION) if row[path] in QUALIFIED}
        witnesses = EXECUTED_WITNESSES.get(row["evidence"], ())
        require(bool(cells) == bool(witnesses), f"qualified cell/receipt mismatch: {row['evidence']}")
        if not witnesses:
            continue
        covered = set()
        for path, owner, case, minimum, capability, values in witnesses:
            selector = dict(zip(WITNESS_FIELDS, values, strict=True))
            require(path in cells and cells[path] == f"qualified-{selector['grade']}",
                    f"wrong qualification grade or path for {row['evidence']}: {path}")
            endpoint = {"publish": "source_endpoint", "receive": "receiver_endpoint"}.get(row["direction"])
            require(endpoint and selector[endpoint] == row["endpoint"]
                    and capability == row["capability"]
                    and selector["codec"].upper() == row["codec"]
                    and selector["structure"] == row["structure"].lower().replace("+", "-"),
                    f"mismatched qualification cell: {row['evidence']} {row['endpoint']}/{row['direction']}")
            requirement = (case, selector, minimum)
            if requirement not in required.setdefault(owner, []):
                required[owner].append(requirement)
            covered.add(path)
        require(covered == cells.keys(), f"qualified cell lacks an executed witness: {row['evidence']}")
        used.add(row["evidence"])
    require(used == EXECUTED_WITNESSES.keys(), "unused executed media witness definition")
    return required


def describe_witnesses(witnesses, path):
    descriptions = []
    for cell, owner, case, _, _, values in witnesses:
        if cell != path:
            continue
        witness = dict(zip(WITNESS_FIELDS, values, strict=True))
        descriptions.append(f"{owner} {case} ({witness['source_endpoint']} to {witness['receiver_endpoint']}; "
                            f"{witness['startup']}; {witness['fault']})")
    return "; ".join(descriptions)


def matrix(contract, corpus):
    fixtures = {}
    for row in rows(corpus):
        pair = row["codec"], row["mode"]
        require(pair not in fixtures, f"duplicate fixture: {pair}")
        fixtures[pair] = row
    require({codec for codec, _ in fixtures} == VIDEO | {"OPUS"}, "unmapped corpus codec")
    contract_rows = list(rows(contract))
    for row in contract_rows:
        require(set(row) == {*KEY, *PATHS, PROTECTION, "evidence"} and None not in row.values(), "invalid contract row")
    explicit = explicit_structures(contract_rows)
    cells = {}
    for row in contract_rows:
        evidence_key = row["evidence"]
        witnesses = EXECUTED_WITNESSES.get(evidence_key, ())
        inventory_key = INVENTORY_EVIDENCE.get(evidence_key, evidence_key)
        if evidence_key == "protected-regional-h264":
            inventory_key = "native-h264-selectable" if row["endpoint"] == "native-rtc" else "lite-h264-temporal"
        inventory = PROOFS.get(inventory_key, "unqualified inventory") if witnesses else PROOFS[inventory_key]
        for endpoint in row["endpoint"].split(","):
            require(endpoint in ENDPOINTS, f"unknown endpoint: {endpoint}")
            for codec in row["codec"].split(","):
                require(codec in VIDEO | {"OPUS", "TOPIC"}, f"unknown codec: {codec}")
                capability = row["capability"]
                allowed = {"whole", "selectable"} if codec in VIDEO else {"audio" if codec == "OPUS" else "data"}
                require(capability in allowed, f"inapplicable capability: {codec} {capability}")
                for direction in directions(row):
                    require(direction in {"publish", "receive"}, f"unknown direction: {direction}")
                    modes = set(row["structure"].split(","))
                    if modes & CORPUS_SELECTORS:
                        require(len(modes) == 1, "corpus selector must stand alone")
                        selector = modes.pop()
                        suffix = "+DD" if selector.endswith("+DD") else ""
                        modes = {
                            mode + suffix for (profile, mode), fixture in fixtures.items()
                            if profile == codec and fixture["sender"] != "missing"
                        }
                        modes -= explicit.get((endpoint, direction, codec, capability), set())
                        require(modes, f"empty corpus selector: {codec} {selector}")
                    for mode in modes:
                        if codec in VIDEO and mode not in {"-", "multiple-encodings"}:
                            require((codec, mode.removesuffix("+DD")) in fixtures, f"unknown mode: {codec} {mode}")
                        subject = (endpoint, direction, codec, mode)
                        for path in PATHS:
                            status = row[path]
                            require(status in STATUSES, f"unknown disposition: {status}")
                            if status == "-":
                                continue
                            owner = describe_witnesses(witnesses, path) if status in QUALIFIED else inventory
                            if status in {"gap", "blocked", "candidate"}:
                                owner = f"codecs: {SIM}; add path/endpoint evidence (related proof: {inventory})"
                            key = (*subject, capability, path)
                            require(key not in cells, f"overlapping dispositions: {key}")
                            cells[key] = (status, owner)
                        if row[PROTECTION] != "-":
                            protected = row[PROTECTION]
                            require(codec in VIDEO and protected in {"gap", "qualified-decoded"},
                                    "protected base requires a decoded continuity witness")
                            key = (*subject, PROTECTION, "regional-diamond")
                            require(key not in cells or cells[key][0] == protected == "gap",
                                    f"overlapping dispositions: {key}")
                            cells[key] = (protected, describe_witnesses(witnesses, PROTECTION) if protected != "gap" else
                                          "continuity: fresh base decode across loss/drain with N-1 capacity")
    require({cell[0] for cell in cells} == ENDPOINTS, "endpoint missing from contract")
    for (codec, mode), row in fixtures.items():
        gap = row["sender"] == "missing"
        if gap or codec not in VIDEO:
            owner = CORPUS
        else:
            owner = f"{CORPUS}, {REPLAY}"
        cells[("fixture", "-", codec, mode, "corpus", "-")] = ("fixture-gap" if gap else "fixture-only", owner)
    return cells


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("contract", type=Path)
    parser.add_argument("corpus", type=Path)
    parser.add_argument("--show", action="store_true", help="print expanded cells as TSV")
    args = parser.parse_args()
    cells = matrix(args.contract, args.corpus)
    required_witnesses(args.contract)
    if args.show:
        print("\t".join((*KEY, "path", "disposition", "proof")))
        for key, value in sorted(cells.items()):
            print("\t".join((*key, *value)))


if __name__ == "__main__":
    main()
