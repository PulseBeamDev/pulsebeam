"""Check CI and local qualification invocations and their retained evidence."""

import argparse
from collections import defaultdict
from copy import deepcopy
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from urllib.parse import unquote, urlsplit
from uuid import UUID
from zipfile import BadZipFile, ZipFile

from proof_receipt import ReceiptError, check_receipt, proof_identity, require


SUITE = "//:test"
CONFIG = "nativelink"
NATIVELINK_ENDPOINT = "grpcs://127.0.0.1:50051"
ZIP_OUTPUT = "test.outputs__outputs.zip"
PROOF_OUTPUT = "proof_receipt.json"
SHA256 = re.compile(r"[0-9a-f]{64}")


@dataclass(frozen=True)
class Proof:
    engine: str
    sources: tuple[str, ...]
    features: tuple[str, ...]
    tools: dict[str, str]
    properties: tuple[str, ...]
    tlc_config: str = ""
    archived_sources: tuple[str, ...] = ()


TRIPLE = "x86_64-unknown-linux-gnu"
KANI_FLAGS = ("--exact", "-Z", "unstable-options")
KANI_TARGET = (TRIPLE, "--edition=2024")
KANI_TOOLS = {"cbmc": "6.11.0", "kani": "0.68.0", "rustc": "rustc 1.100.0-nightly (8925ea358 2026-08-20)",
              "solver": "cadical"}
VERUS_FLAGS = ("--no-cheating", "--rlimit", "10", "--crate-type=lib", "--edition=2024", TRIPLE)
VERUS_TOOLS = {"commit": "c2ee7483d80a0141c54b29955b53c1b4f8774bf6", "rustc": f"1.100.1-{TRIPLE}",
               "solver": "Z3 4.16.0", "verus": "0.2026.12.13.c2ee748"}


def verus(source, property_name, *, fragments=()):
    return Proof("verus", (source, *fragments), VERUS_FLAGS, VERUS_TOOLS, (property_name,))


def tlc(sources, config, properties, *, check_deadlock=True, archived_sources=()):
    return Proof("tlc", sources, ("bfs", "workers=1", "fp=0", f"check_deadlock={check_deadlock}"),
                 {"tlc": "2026.12.16.022133 (rev: 7c00e6c)"}, properties, config, archived_sources)


def rtp_packet(harness, unwind, claims):
    return Proof("kani", ("crates/pulsebeam-transport/tests/fuzz/rtp_bounds_proof.rs",
                           "crates/pulsebeam-core/src/packet.rs"),
                 ("--harness", harness, *KANI_FLAGS, "--unwind", str(unwind), *KANI_TARGET),
                 KANI_TOOLS, tuple(f"{harness}: {claim}" for claim in claims))


RTP_PACKET_FIELDS = ("exact acceptance and error partition", "exact payload and padding range",
                     "exact field projection in network order")
RTP_EXTENSION_CLAIMS = ("exact recognized profile dispatch", "exact extension transition and value span",
                        "iterator stops or strictly consumes its bounded suffix", "extension element fits exactly",
                        "incomplete extension refused")
ADMISSION = "crates/pulsebeam/qa/admission/"
ADMISSION_SAFETY = ("TypeOK", "ReservationMatchesSelected", "CommittedWithReservation", "ExclusivePhysicalOwner",
                    "ObservedCutoffMatchesAttempt")
SERIAL_SOURCE = "crates/pulsebeam-core/src/rtp_serial.rs"
AGENT_CORE = "agents/pulsebeam-agent-core/"
# Pin evidence owners and claims, not the test inventory. Bazel supplies the latter in the BEP.
PROOFS = {
    "//agents/pulsebeam-agent-core:session_effect_transition_proof": Proof(
        "verus", (AGENT_CORE + "src/session_effect.rs", AGENT_CORE + "qa/session_effect_proof.rs"),
        VERUS_FLAGS, VERUS_TOOLS, (
            "session_effect_step: generation and operation fences, installation credit, partial/coalesced evaluation, cutoff and stable repair descent",
        )),
    "//tools:kani_host_contract": Proof("kani", ("tools/kani/host_proof.rs", SERIAL_SOURCE),
        ("--harness", "extend_across_wrap", *KANI_FLAGS, *KANI_TARGET, "unwind=4"), KANI_TOOLS,
        ("extend_across_wrap: assertion: extension preserves consecutive coordinates",
         "extend_across_wrap: cover: sequence wrap reached")),
    "//crates/pulsebeam-core:fabric_projection_bits": Proof("kani", (
        "crates/pulsebeam-core/qa/fabric_projection_proof.rs",
        "crates/pulsebeam-core/src/fabric/wan/window_bits.rs"),
        (*KANI_FLAGS, *KANI_TARGET, "window_coordinates", "window_policy"), KANI_TOOLS,
        ("window_coordinates: exact aligned window start",
         "window_coordinates: exact low sequence bits", "window_coordinates: exact full position in the selected half-window",
         "window_coordinates: final position without overflow", "window_coordinates: rollover rejected in previous window",
         "window_coordinates: rollover admitted in next window", "window_policy: exact WAN form and registry bit boundaries",
         "window_policy: all registered IDs allowed by bit gate", "window_policy: hop extension not in emission mask")),
    "//crates/pulsebeam-core:media_identity_window_proof": Proof("kani", (
        "crates/pulsebeam-core/qa/media_identity_window_proof.rs",
        "crates/pulsebeam-core/src/fabric/media_source/window.rs",
        "crates/pulsebeam-core/src/fabric/media_source.rs",
    ), ("--harness", "media_identity_window", *KANI_FLAGS, *KANI_TARGET, "unwind=2", "control=forget-resume-floor"),
        KANI_TOOLS, (
            "position frontier matches exact admission and forgets monotonically",
            "late hole in the recorded window", "extended position crosses 16-bit wrap",
            "final extended position", "advancing primary resumes idle window",
            "forgotten position stays behind retention floor", "forget-resume-floor fails the frontier assertion",
        )),
    "//crates/pulsebeam-core:rtp_serial_proof": Proof("kani", (
        "crates/pulsebeam-core/qa/rtp_serial_proof.rs", SERIAL_SOURCE),
        (*KANI_FLAGS, *KANI_TARGET, "exact_u16", "exact_u32"), KANI_TOOLS,
        tuple(f"exact_{width}: {claim}" for width in ("u16", "u32") for claim in (
            "nearest congruent RTP coordinate", "extension accepted", "half-cycle ambiguous", "before origin",
            "position overflow"))),
    "//crates/pulsebeam-rtc:rtc_storage_reservation_proof": verus(
        "crates/pulsebeam-rtc/src/rtp_config/storage/reservation.rs",
        "reserve_replacement: exact retained-plus-added admission including exact fill and refusal on underflow or overflow"),
    "//crates/pulsebeam-feedback:flight_conservation_proof": Proof("kani", (
        "crates/pulsebeam-feedback/qa/flight_proof.rs",
        "crates/pulsebeam-feedback/src/sender/flight.rs",
        "crates/pulsebeam-feedback/src/sender.rs",
        "crates/pulsebeam-feedback/src/sender/feedback.rs",
    ), ("--harness", "retire_flight_charge", *KANI_FLAGS, *KANI_TARGET, "unwind=2", "control=leave-charge-live"),
        KANI_TOOLS, (
            "charge is retired exactly once without consuming other flight",
            "last funded charge released", "another funded charge preserved", "unfunded disposition requested",
            "leave-charge-live fails flight conservation",
        )),
    "//crates/pulsebeam-dtls:association_state_proof": Proof("kani", (
        "crates/pulsebeam-dtls/qa/association_state_proof.rs",
        "crates/pulsebeam-dtls/src/association_output.rs",
        "crates/pulsebeam-dtls/src/lib.rs",
    ), ("--harness", "association_poll_authority", *KANI_FLAGS, "--unwind", "7", *KANI_TARGET,
        "control=bypass-pin"), KANI_TOOLS, (
        "Association poll agrees with the authority contract", "pre-auth offer later exported",
        "pin mismatch discards pending offer and stays closed", "peer close with pending offer",
        "local discard after Connected before export", "repeated negotiation fails closed",
        "wrong WAN profile fails closed", "premature application fails closed",
        "repeated handshake after Connected", "bypass-pin fails the authority assertion",
    )),
    "//crates/pulsebeam-transport:ice_demux_proof": tlc(
        ("crates/pulsebeam-transport/qa/IceOwnership.tla",
         "crates/pulsebeam-steer/src/ownership.rs",
         "crates/pulsebeam-transport/qa/ice_ownership_table.rs",
         "crates/pulsebeam-transport/qa/ice_ownership_contract.py"),
        "ice_ownership.cfg", ("TypeOK", "LiveOwnerWasIssued", "ExactLookup", "TransitionAgreement",
                              "overlap_reachable"), check_deadlock=False,
        archived_sources=("IceOwnershipRust.tla", "ice_ownership_overlap.cfg")),
    "//crates/pulsebeam-transport:replay_window_boundary_proof": Proof("kani", (
        "crates/pulsebeam-transport/qa/replay_window_vectors.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/srtp/replay_window.rs",
    ), ("--harness", "replay_boundary_vectors", *KANI_FLAGS, "--unwind", "2", *KANI_TARGET), KANI_TOOLS, (
        "boundary vector matches decision and exact next state", "distance 63 empty bit exercised",
        "distance 63 set bit exercised", "distance 64 exercised", "advance by 63 exercised", "advance by 64 exercised",
    )),
    "//crates/pulsebeam-transport:replay_window_refinement_proof": Proof("verus", (
        "crates/pulsebeam-transport/qa/replay_window_refinement.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/srtp/replay_window.rs",
    ), VERUS_FLAGS, VERUS_TOOLS, (
        "refine_history: exact decision, monotone highest, unchanged rejection and full history refinement for every prefix",
    )),
    "//crates/pulsebeam-transport:srtp_transmit_index_numeric_proof": Proof("kani", (
        "crates/pulsebeam-transport/qa/transmit_index_kani.py",
        "crates/pulsebeam-transport/qa/transmit_index_proof.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/srtp/srtcp_tx.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/srtp/wan/index.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/srtp/wan/write.rs",
    ), (*KANI_FLAGS, "--unwind", "2", *KANI_TARGET, "wan_window: --cbmc-args --arrays-uf-always"), KANI_TOOLS, (
        "SRTCP refuses at or above terminal without taking the buffer",
        "SRTCP increments once on successful reservation only",
        "SRTCP last permitted success requested",
        "SRTCP terminal success requested",
        "SRTCP above-terminal success requested",
        "SRTCP unfunded reservation requested",
        "WAN requires the aligned original-index half and preserves the full index",
        "WAN spends only the unused position in the correct half",
        "WAN changes exactly the selected bitmap bit on spend",
        "WAN last original index requested",
        "WAN lower unused half requested",
        "WAN wrong half requested",
        "WAN used position requested",
        "WAN misaligned start requested",
        "WAN accepted originals are distinct for one transmit owner",
        "WAN repeat of an accepted original requested",
        "WAN two accepted originals reached",
        "WAN only exact success commits and only definite zero returns the same pending item",
        "WAN exact unmarked write requested",
        "WAN exact ECT0 write requested",
        "WAN short write requested",
        "WAN over-counted write requested",
        "WAN definite zero requested",
        "WAN failure requested",
        "WAN MTU refusal requested",
        "WAN uncertain write requested",
        "control allow-terminal fails only: SRTCP refuses at or above terminal without taking the buffer",
        "control count-refusal fails only: SRTCP increments once on successful reservation only",
        "control ignore-window-half fails only: WAN requires the aligned original-index half and preserves the full index",
        "control do-not-spend fails only: WAN accepted originals are distinct for one transmit owner",
        "control accept-short fails only: WAN only exact success commits and only definite zero returns the same pending item",
    )),
    "//crates/pulsebeam-transport:packet_sequence_proof": Proof("kani", (
        "crates/pulsebeam-transport/tests/fuzz/sequence_proof.rs",
        "crates/pulsebeam-core/src/packet.rs",
        "crates/pulsebeam-transport/tests/fuzz/sequence_predicate.rs"),
        ("--harness", "rtp_sequence_byte_order", *KANI_FLAGS, "--unwind", "4", *KANI_TARGET), KANI_TOOLS,
        ("RTP sequence octets match network order", "truncated RTP header is rejected",
         "distinct sequence octets reached")),
    "//crates/pulsebeam-transport:rtcp_compound_iteration_proof": Proof("kani", (
        "crates/pulsebeam-transport/tests/fuzz/rtcp_compound_proof.rs",
        "crates/pulsebeam-core/src/packet.rs"),
        ("--harness", "compound_iteration", *KANI_FLAGS, "--unwind", "5", *KANI_TARGET),
        KANI_TOOLS, tuple(f"compound_iteration: {claim}" for claim in (
            "only the empty input fails compound construction", "exact member error or body span and fields",
            "cursor and report count match exact progress or terminal framing error",
            "end of iteration stays terminal", "multiple members accepted",
            "trailing partial header terminates", "trailing partial body terminates",
            "nonfinal padding rejected", "final padding accepted",
            "accepted member follows rejected framed member"))),
    "//crates/pulsebeam-transport:rtp_short_datagrams_proof": rtp_packet("short_datagrams", 4,
        (*RTP_PACKET_FIELDS, "short extension yields no elements", "minimal header accepted",
         "complete length rejected", "empty extension accepted")),
    "//crates/pulsebeam-transport:rtp_csrc_and_padding_proof": rtp_packet("csrc_and_padding", 4,
        (*RTP_PACKET_FIELDS, "all CSRCs and maximum padding fit",
         "padding rejected independently of CSRC length", "partial CSRC list rejected")),
    "//crates/pulsebeam-transport:rtp_extension_one_byte_proof": rtp_packet(
        "extension_one_byte", 4, RTP_EXTENSION_CLAIMS),
    "//crates/pulsebeam-transport:rtp_extension_two_byte_proof": rtp_packet(
        "extension_two_byte", 4, RTP_EXTENSION_CLAIMS),
    "//crates/pulsebeam-auth:grant_projection_proof": Proof("kani", (
        "crates/pulsebeam-auth/qa/grant_projection_proof.rs", "crates/pulsebeam-core/src/auth/projection.rs"),
        (*KANI_FLAGS, *KANI_TARGET, "preserves_grant_scope"), KANI_TOOLS,
        ("projection acceptance", "projection preserves credential and binding", "scope does not widen",
         "scoped grants are not discarded", "fresh join denied", "existing identity denied", "renewal removes join",
         "roomless presence", "bound non-join allowed", "room binding decisive", "expiry boundary decisive")),
    "//crates/pulsebeam-clock:affine_time_proof": Proof("rational", tuple(
        f"crates/pulsebeam-clock/{path}" for path in (
            "qa/affine_time_proof.py", "src/domain/affine_time.vectors", "src/domain.rs",
            "src/domain/affine.rs", "src/domain/affine_time_tests.rs", "src/domain_tests.rs",
            "src/domain/timeline.rs", "src/lib.rs", "src/time.rs")),
        ("finite-grid-v1", "seed=0xaff11e"), {"python-fractions": "3.12.16"},
        ("signed affine floor and Euclidean residue, including wide products and checked overflow",
         "exact slew crossing and ties preserve the sealed RTP frontier",
         "sender report drift and measurement intervals intersect at exact rational edges",
         "reject truncate-negative-half-tie and floor-report-drift-edge")),
    "//tools:verus_host_contract": verus("tools/verus/host_proof.rs", "bounded_add: bounded sum postcondition"),
    "//crates/pulsebeam:admission_credit_proof": verus(
        "crates/pulsebeam/src/control/controller/ownership/admission_credit.rs",
        "admission_credit: exact admission credit and refusal"),
    "//crates/pulsebeam:regional_floor_proof": verus(
        "crates/pulsebeam/src/cluster/generation_floor_transition.rs",
        "PendingWrite::complete: monotone scoped floor and durability-gated admission"),
    "//crates/pulsebeam:result_credit_numeric_proof": verus("crates/pulsebeam/src/control/controller/ownership/result/credit.rs",
        "consume_reservation: exact substitution of one reservation by the materialized byte charge and conservation at the permit split"),
    "//crates/pulsebeam:ticket_ledger_proof": verus("crates/pulsebeam/src/control/controller/ownership/ticket_ledger.rs",
        "Ledger::conservation: arbitrary history conservation of UUID binding slots, pending work and principal-local pins"),
    "//crates/pulsebeam:ownership_physical_index_proof": verus(
        "crates/pulsebeam/src/control/controller/ownership/physical_index.rs",
        "step: physical slots and both indices agree; an inexact receipt never earns the right to remove work"),
    "//crates/pulsebeam:replacement_ack_refinement": Proof("verus", (
        "crates/pulsebeam/src/control/controller/cutoff/ack.rs",
        ADMISSION + "replacement_relation.rs", ADMISSION + "replacement_effect_refinement.rs",
    ), VERUS_FLAGS, VERUS_TOOLS,
        ("cutoff_ack_refines_step: issuance and exact one-shot ACK accounting against RequestCutoff and ObserveCutoff",)),
    "//crates/pulsebeam:replacement_edge_view": verus(ADMISSION + "replacement_relation.rs",
        "edge_next: exact labelled successors including disabled labels and self-loops; matching Init, unique state and label encodings"),
    "//crates/pulsebeam:replacement_invariant_proof": verus(ADMISSION + "replacement_relation.rs",
        "replacement_induction: initialization, arbitrary-step preservation, and install retirement provenance"),
    "//crates/pulsebeam:source_selection_kernel_proof": Proof("kani", (
        "crates/pulsebeam/qa/source_selection_proof.rs",
        "crates/pulsebeam/src/control/lifecycle/source_selection.rs",
        "crates/pulsebeam/src/control/lifecycle.rs",
    ), ("--harness", "exact_named_source", *KANI_FLAGS, *KANI_TARGET, "unwind=6", "control=first-wins"), KANI_TOOLS, (
        "selection returns exactly one eligible publication", "current local owner reached",
        "one owner on several paths reached", "distinct eligible publications reached",
        "stale local connection reached", "last eligible candidate reached",
        "first-wins fails the exact selection assertion",
    )),
    "//crates/pulsebeam:replacement_retirement_refinement": Proof("verus", (
        "crates/pulsebeam/src/control/controller/cutoff.rs",
        "crates/pulsebeam/src/control/controller/ownership.rs",
        "crates/pulsebeam/src/control/controller/ownership/bookkeeping.rs",
        "crates/pulsebeam/src/control/controller/ownership/install.rs",
        "crates/pulsebeam/src/control/controller/ownership/physical_index.rs",
        "crates/pulsebeam/src/control/controller/ownership/ticket_ledger.rs",
        "crates/pulsebeam/src/control/controller/ownership/ticket_ledger/retirement.rs",
        ADMISSION + "replacement_relation.rs", ADMISSION + "replacement_retirement_refinement.rs",
    ), VERUS_FLAGS, VERUS_TOOLS, (
        "replacement_retirement_refines_step: exact successful cutoff completion removes only its predecessor pin "
        "and enables only the sole selected candidate cut",
    )),
    "//crates/pulsebeam:replacement_publication_refinement": Proof("verus", (
        "crates/pulsebeam/src/control/controller/ownership/install.rs",
        "crates/pulsebeam/src/control/controller/ownership/physical_index.rs",
        "crates/pulsebeam/src/control/lifecycle.rs",
        ADMISSION + "replacement_relation.rs", ADMISSION + "replacement_step_refinement.rs",
    ), VERUS_FLAGS, VERUS_TOOLS, (
        "replacement_publish_refines_step: exact selected applied receipt to publication refines Commit; "
        "reject and retry stutter at the publication cut",
    )),
    "//crates/pulsebeam:media_permit_admission_proof": verus(
        "crates/pulsebeam/src/control/controller/regional_routing/media_permit/permit_check.rs",
        "permit_check: exact admission and remaining lease time after the checked path and signed window"),
    "//crates/pulsebeam:mesh_lifecycle_transition_proof": verus("crates/pulsebeam/src/cluster/mesh/lifecycle.rs",
        "route_action: one-second live-route hold and disjoint nonduplicate standby paths"),
    "//crates/pulsebeam:mesh_path_proof": verus("crates/pulsebeam/src/cluster/mesh/search.rs",
        "shortest_paths: terminating exact minimum simple paths and reachability, including lexicographic ties"),
    "//crates/pulsebeam:protection_envelope_numeric_proof": verus(
        "crates/pulsebeam/src/link/wan_host/egress/protection.rs",
        "Envelope::funding: exact complete IPv6 plus UDP plus protected payload debit, capped rate accrual and strict deadline"),
    "//crates/pulsebeam:reference_snapshot_numeric_proof": verus("crates/pulsebeam/src/clock/reference/projection.rs",
        "project: checked monotone wall projection, exact qualification, aged uncertainty and expiry"),
    "//crates/pulsebeam-runtime:migration_ownership_proof": verus(
        "crates/pulsebeam-runtime/src/rt/migration_ownership.rs",
        "Transit::install: affine move, registration-gated install, and generation fencing",
        fragments=("crates/pulsebeam-runtime/src/rt/migration_bootstrap.rs",)),
    "//crates/pulsebeam:admission_model": tlc((ADMISSION + "AdmissionReplacement.tla",), "safe.cfg",
                                             ADMISSION_SAFETY, check_deadlock=False),
    "//crates/pulsebeam:admission_progress": tlc((ADMISSION + "AdmissionProgress.tla",
        ADMISSION + "AdmissionReplacement.tla"), "fair.cfg", (*ADMISSION_SAFETY, "ProgressAndRelease")),
    "//crates/pulsebeam:tlc_result_contract": tlc((ADMISSION + "ResultContract.tla",), "complete.cfg",
                                                 ("TypeOK", "Settled")),
    "//crates/pulsebeam:branch_lease_model": tlc(
        ("crates/pulsebeam/qa/branch_lease/BranchLease.tla",), "branch-lease.cfg",
        ("TypeOK", "LeaseOwnership", "ExactBranchAck", "AuthorizedSend", "ProtectedOverlap", "LeaseContract"),
        check_deadlock=False),
    "//crates/pulsebeam:regional_boot_model": tlc((ADMISSION + "RegionalBoot.tla",), "conditional-direct-progress.cfg",
        ("TypeOK", "OwnerAgreement", "DurablePublication", "MonotoneAuthority", "ConditionalProgress")),
    "//crates/pulsebeam:catalog_watch_recovery_model": tlc(
        ("crates/pulsebeam/qa/catalog/CatalogWatchRecovery.tla",), "watch-fair.cfg",
        ("TypeOK", "CoherentCompleteLive", "LiveHasCurrentPermission", "StaleRevisionCannotReplace",
         "EventualVisibility"), check_deadlock=False),
    "//crates/pulsebeam:declaration_cut_model": tlc(
        ("crates/pulsebeam/qa/declarations/DeclarationCut.tla",), "cut.cfg",
        ("TypeOK", "ScopedBound", "FinalProvenance", "CutStep", "OwnerAgreement"), check_deadlock=False),
    "//crates/pulsebeam:declaration_association_model": tlc(
        ("crates/pulsebeam/qa/declarations/DeclarationAssociation.tla",), "association.cfg",
        ("TypeOK", "AssociationAgreement", "FifoOrder", "ScopedWithdraw", "Recovery"), check_deadlock=False),
    "//crates/pulsebeam:mesh_exchange_proof": tlc(
        ("crates/pulsebeam/qa/mesh/MeshExchangeRefinement.tla", "crates/pulsebeam/qa/mesh/MeshSync.tla"),
        "mesh-edges.cfg", ("ProjectionOK", "MonotoneEnrollment"), check_deadlock=False),
    "//crates/pulsebeam:mesh_sync_model": tlc(
        ("crates/pulsebeam/qa/mesh/MeshSync.tla",), "mesh-sync.cfg",
        ("TypeOK", "BilateralEdgeAdmission", "MonotoneEnrollment", "ConditionalConvergence"), check_deadlock=False),
    "//crates/pulsebeam:routed_discovery_model": tlc(
        ("crates/pulsebeam/qa/routed_discovery/RoutedDiscovery.tla",), "safety.cfg",
        ("TypeOK", "Scoped", "DurablyBacked", "QualifiedAvailability")),
}

SIM_MANIFEST = r"simulations/run-[^/]+/manifest\.json"
REGIONAL_MANIFEST = r"regional-replay-[^/]+/nominal/" + SIM_MANIFEST
REQUIRED_CHECKS = {
    "//agents/pulsebeam-agent-core:unit_tests",
    "//crates/pulsebeam:cluster_tests",
    "//crates/pulsebeam:replacement_correspondence",
    "//crates/pulsebeam:transport_conformance",
    "//crates/pulsebeam:unit_tests",
    "//crates/pulsebeam-clock:unit_tests",
    "//crates/pulsebeam-core:core_wire_values",
    "//crates/pulsebeam-core:dd_eligibility_histories",
    "//crates/pulsebeam-core:dd_projection_wire_owner",
    "//crates/pulsebeam-core:unit_tests",
    "//crates/pulsebeam-link:unit_tests",
    "//crates/pulsebeam-membership:unit_tests",
    "//crates/pulsebeam-rtc:negotiation_offer_boundary",
    "//crates/pulsebeam-rtc:unit_tests",
    "//crates/pulsebeam-simulator:scenario_driver_contract",
    "//crates/pulsebeam-transport:unit_tests",
    "//crates/pulsebeam-udp:transport_conformance",
    "//server/auth:contract",
    "//tools:qa_evidence_contract",
    "//tools:workflow_contract",
}
SIM_PACKAGE = "//crates/pulsebeam-simulator:"
SIM_REPLAY_TARGETS = {
    SIM_PACKAGE + "tcp_transport": SIM_PACKAGE + "tcp_replay",
    SIM_PACKAGE + "membership_fast": SIM_PACKAGE + "membership_replay",
}
SIM_CASES = {
    SIM_PACKAGE + "tcp_transport": {
        "tests::tcp_transport::pooled_http_post_survives_partition_without_duplicate_admission",
        "tests::tcp_transport::retransmitted_fin_drains_after_receive_backpressure",
    },
    SIM_PACKAGE + "membership_fast": {"membership::membership_discovery_partition_restart_and_stale_replay"},
    SIM_PACKAGE + "mixed_topics": {"tests::lite::topics::mixed_topic_lifetimes"},
}
BASE_WITNESSES = {
    "//crates/pulsebeam:catalog_watch_contract": ("tlc/rust-owner-replay", (r"catalog_watch_replay\.json",)),
    "//crates/pulsebeam-rtc:sctp_lifetime_proof": ("finite-enumeration+rust-owner-witnesses", (
        r"proof_receipt\.json",
    )),
    "//crates/pulsebeam-transport:association_transport_transitions": ("rust-typed-transitions", (
        r"transport-transitions\.json",
    )),

    "//crates/pulsebeam-simulator:admission_refinement": ("simulation/tlc", (
        r"owner-witness\.json", r"model-trace\.json", r"rtc-install-witness\.json", r"lite-install-witness\.json",
    )),
    "//apps/meet:bombadil_contract": ("bombadil", (r"lobby\.json", r"inverted\.json", r"missing-premise\.json")),
    "//agents/pulsebeam-agent-web:web_runtime_browser": ("browser", ()),
    "//agents/pulsebeam-agent-web:meet_product_browser": ("browser", ()),
}

REGIONAL_STAGE = "regional-histories"
MEDIA_STAGE = "media-qualification"
MEDIA_SUITE = SIM_PACKAGE + "media_qualification_stage"
MEDIA_LINT = SIM_PACKAGE + "media_qualification"
REGIONAL_SUITE = SIM_PACKAGE + "regional_contract_histories"
REGIONAL_CASE = "tests::native_runtime::provisioned::regional::"
CATALOG_OWNER = "//crates/pulsebeam:catalog_watch_contract"
DIRECTED_REPLAY_OWNER = SIM_PACKAGE + "regional_replay_contract"
MISSING_CLAIM_OWNER = SIM_PACKAGE + "weighted_fanout_replay"
MISSING_CLAIM_TOKEN = "control-loss-media-lease-drain"


@dataclass(frozen=True)
class RegionalSimulation:
    case: str
    claims: tuple[str, ...] = ()
    case_prefix: str = ""
    member: str = SIM_MANIFEST
    seed: int | None = None


REGIONAL_SIMULATIONS = {
    SIM_PACKAGE + "regional_latest": RegionalSimulation(
        "tests::native_runtime::provisioned::fabric_wan_diamond_converges",
        ("latest-diamond-recover-withdraw",)),
    SIM_PACKAGE + "regional_reliable": RegionalSimulation(
        "tests::native_runtime::provisioned::provisioned_wan_ordered_repairs_after_relay_eviction",
        ("reliable-transit-repair",)),
    SIM_PACKAGE + "regional_unreliable": RegionalSimulation(
        "tests::native_runtime::provisioned::provisioned_wan_delivers_lossy_sdk_fragments",
        ("unreliable-wan-fragments",)),
    SIM_PACKAGE + "branch_lifetime_replay": RegionalSimulation(
        REGIONAL_CASE + "sibling_regions_share_a_wan_branch_and_reroute_without_replacing_the_source",
        ("cost-flip-gateway-loss-withdraw",), seed=1),
    MISSING_CLAIM_OWNER: RegionalSimulation(
        REGIONAL_CASE + "regional_weighted_routes_aggregate_child_demand",
        ("media-blackhole-control-progress", MISSING_CLAIM_TOKEN), seed=1),
    SIM_PACKAGE + "production_soak": RegionalSimulation(
        REGIONAL_CASE + "regional_h264_protected_pair_reports_isolation_and_recovers_degraded",
        ("both-arms-lost-stable-repair",), case_prefix=REGIONAL_CASE + "regional_h264_protected_"),
    SIM_PACKAGE + "regional_discovery_reconnect": RegionalSimulation(
        REGIONAL_CASE + "regional_wan_does_not_route_foreign_project_demand_for_the_same_names",
        ("cross-tenant-reconnect",)),
    SIM_PACKAGE + "routed_media_recovery": RegionalSimulation(
        REGIONAL_CASE + "recovery::routed_media_recovery",
        ("live-routed-clock-loss-recovery", "stale-old-boot-reply-retired"), seed=1),
    DIRECTED_REPLAY_OWNER: RegionalSimulation(REGIONAL_CASE + "replay::directed_cut_and_repair",
                                              member=REGIONAL_MANIFEST),
}
REGIONAL_OWNERS = REGIONAL_SIMULATIONS.keys() | {CATALOG_OWNER}
CATALOG_WIRE = ("open.frame", "initial_page_2.frame", "query_page_2.frame")


class MissingRegionalClaim(ReceiptError):
    def __init__(self, label, case, claim):
        super().__init__(f"{label}: {case}: missing reached claim {claim}")
        self.claim = claim


SINGLETONS = {
    "started": "started", "buildMetadata": "buildMetadata", "workspaceStatus": "workspaceStatus",
    "optionsParsed": "optionsParsed", "pattern": "expanded", "buildFinished": "finished",
}
EVENTS = SINGLETONS.keys() | {"configuration", "structuredCommandLine", "targetConfigured", "targetCompleted", "testSummary", "testResult"}


def unique_object(pairs):
    values = {}
    for key, value in pairs:
        require(key not in values, f"duplicate JSON key: {key}")
        values[key] = value
    return values


def read_events(path):
    events = defaultdict(list)
    seen = set()
    ended = False
    with path.open() as stream:
        for n, line in enumerate(stream, 1):
            event = json.loads(line, object_pairs_hook=unique_object)
            require(not ended, "BEP has events after lastMessage")
            kind, = event["id"]
            require(n != 1 or kind == "started", "BEP must start with BuildStarted")
            ended = event.get("lastMessage") is True
            if kind in EVENTS:
                key = json.dumps(event["id"], sort_keys=True)
                require(key not in seen, f"duplicate BEP event: {key}")
                seen.add(key)
                events[kind].append(event)
    require(ended, "missing BEP lastMessage (empty or truncated stream)")
    return events


def one(items, context):
    require(len(items) == 1, f"missing or duplicate {context}")
    return items[0]


def same_keys(expected, actual, context):
    missing, extra = set(expected) - set(actual), set(actual) - set(expected)
    require(not missing and not extra, f"{context}: missing {sorted(missing)}; excluded/unexpected {sorted(extra)}")


def invocation(events, candidate, invocation_id, workspace):
    info = {key: one(events[key], key)[payload] for key, payload in SINGLETONS.items()}
    started, finished = info["started"], info["buildFinished"]
    require(started["uuid"] == invocation_id and started["command"] == "test"
            and Path(started["workspaceDirectory"]).resolve() == workspace,
            "BEP is not from the requested test invocation/workspace")
    require(finished["exitCode"]["name"] == "SUCCESS" and finished["overallSuccess"] is True,
            "Bazel test invocation did not succeed")
    require(info["buildMetadata"]["metadata"].get("QA_CANDIDATE") == candidate, "wrong BEP candidate metadata")
    status = unique_object((item["key"], item.get("value")) for item in info["workspaceStatus"]["item"])
    fingerprint = status.get("STABLE_SIM_FINGERPRINT", "")
    require(status.get("STABLE_SIM_REVISION") == candidate and status.get("STABLE_SIM_DIRTY") == "false"
            and SHA256.fullmatch(fingerprint), "Bazel did not test the clean requested candidate")
    options = info["optionsParsed"]["cmdLine"]
    require([arg for arg in options if arg.startswith("--config=")] == [f"--config={CONFIG}"],
            f"BEP expected only the {CONFIG} configuration")
    for name in ("remote_executor", "remote_cache"):
        require([arg for arg in options if arg.startswith(f"--{name}=")] == [f"--{name}={NATIVELINK_ENDPOINT}"],
                f"wrong effective {CONFIG} {name}")
    require_unfiltered(options)
    labels = suite_selection(events, SUITE)
    return labels, *invocation_interval(started, finished), fingerprint


def require_unfiltered(options):
    require(not any(arg.startswith(("--test_tag_filters=", "--test_size_filters=", "--test_timeout_filters=",
                                    "--test_lang_filters=", "--test_filter=")) and arg.split("=", 1)[1]
                    for arg in options), "BEP used an excluded-test filter")


def suite_selection(events, suite):
    pattern = one(events["pattern"], "test selection")
    require(pattern["id"]["pattern"]["pattern"] == [suite], f"expected only {suite}")
    expansion = one(pattern["expanded"]["testSuiteExpansions"], "root test suite expansion")
    labels = expansion["testLabels"]
    require(expansion["suiteLabel"] == suite and labels and len(labels) == len(set(labels)),
            "missing, empty or duplicate root test suite expansion")
    selected = [child["targetConfigured"]["label"] for child in pattern["children"] if "targetConfigured" in child]
    require(len(selected) == len(set(selected)), "duplicate target in test pattern")
    same_keys(labels, selected, "announced configurations vs suite expansion")
    return labels


def invocation_interval(started, finished):
    start, finish = int(started["startTimeMillis"]), int(finished["finishTimeMillis"])
    require(0 < start <= finish, "invalid BEP invocation interval")
    return start, finish


def local_stage_invocation(events, workspace, suite, owners):
    started = one(events["started"], "started")["started"]
    invocation_id = started["uuid"]
    require(str(UUID(invocation_id)) == invocation_id and started["command"] == "test"
            and Path(started["workspaceDirectory"]).resolve() == workspace,
            "BEP is not from a test invocation in this workspace")
    finished = one(events["buildFinished"], "buildFinished")["finished"]
    require(finished["exitCode"]["name"] == "SUCCESS" and finished["overallSuccess"] is True,
            "Bazel test invocation did not succeed")
    options = one(events["optionsParsed"], "optionsParsed")["optionsParsed"]["cmdLine"]
    require(f"--config={CONFIG}" not in options
            and not any(arg.startswith(("--remote_executor=", "--remote_cache=")) and arg.split("=", 1)[1]
                        for arg in options), "BEP did not use local execution")
    require_unfiltered(options)
    labels = suite_selection(events, suite)
    same_keys(owners, labels, f"{suite} evidence owners")
    return invocation_id, labels, *invocation_interval(started, finished)


def configured_id(identifier):
    return identifier["label"], identifier["configuration"]["id"]


def configuration_graph(events, labels):
    configs = {event["id"]["configuration"]["id"] for event in events["configuration"] if event["configuration"]}
    expected = set()
    for event in events["targetConfigured"]:
        label = event["id"]["targetConfigured"]["label"]
        require(bool(event["configured"].get("testSize")), f"{label}: not a configured test")
        child = one([child["targetCompleted"] for child in event["children"] if "targetCompleted" in child],
                    f"{label} target configuration")
        key = configured_id(child)
        require(key[0] == label and key not in expected and key[1] in configs and SHA256.fullmatch(key[1]),
                f"{label}: invalid or duplicate target configuration")
        expected.add(key)
    same_keys(labels, (label for label, _ in expected), "configured tests vs suite expansion")
    completed = {}
    for event in events["targetCompleted"]:
        key = configured_id(event["id"]["targetCompleted"])
        require(key not in completed and event["completed"]["success"] is True,
                f"{key}: unsuccessful or duplicate target completion")
        completed[key] = event
    same_keys(expected, completed, "completed vs configured tests")
    return completed


def results_by_configuration(events, completed, kind):
    results = {}
    for event in events[kind]:
        identifier = event["id"][kind]
        key = configured_id(identifier)
        require(key not in results, f"{key}: duplicate {kind}")
        require(key in completed, f"{key}: excluded/unexpected {kind}")
        require({kind: identifier} in completed[key]["children"], f"{key}: unannounced {kind}")
        if kind == "testResult":
            require(all(type(identifier[name]) is int and identifier[name] == 1
                        for name in ("run", "shard", "attempt")), f"{key}: CI expects one unsharded attempt")
        results[key] = event[kind]
    same_keys(completed, results, kind)
    return results


def execution_mode(result, summary, start, finish, label):
    count = summary["totalRunCount"]
    require(result["status"] == summary["overallStatus"] == "PASSED" and type(count) is int and count == 1,
            f"{label}: expected one passing test result and summary")
    local = result.get("cachedLocally", False)
    remote = result.get("executionInfo", {}).get("cachedRemotely", False)
    cached = summary.get("totalNumCached", 0)
    require(type(local) is bool and type(remote) is bool and not (local and remote)
            and type(cached) is int and cached == int(local or remote), f"{label}: inconsistent cache evidence")
    if local or remote:
        return "cached-local" if local else "cached-remote"
    require(start <= int(result["testAttemptStartMillisEpoch"]) <= finish, f"{label}: stale executed test result")
    return "executed"


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def file_path(uri):
    location = urlsplit(uri)
    require(location.scheme == "file" and not (location.netloc or location.query or location.fragment)
            and location.path.startswith("/"), f"expected a local archived output URI: {uri}")
    return Path(unquote(location.path))


def read_member(archive, pattern):
    entry = one([item for item in archive.infolist() if re.fullmatch(pattern, item.filename)],
                f"archive member {pattern}")
    require(not entry.is_dir() and entry.file_size > 0, f"empty archive member: {entry.filename}")
    return entry.filename, archive.read(entry)


def read_proof(archive, label, proof, workspace):
    name, raw = read_member(archive, r"(?:.*/)?proof_receipt\.json")
    require(name == PROOF_OUTPUT, f"{label}: unexpected proof receipt path: {name}")
    receipt = json.loads(raw, object_pairs_hook=unique_object)
    sources = {Path(path).name if proof.tlc_config else path: sha256(workspace / path) for path in proof.sources}
    if proof.tlc_config:
        _, config = read_member(archive, re.escape(proof.tlc_config))
        sources["Model.cfg"] = hashlib.sha256(config).hexdigest()
    for archived in proof.archived_sources:
        require(archived not in sources, f"{label}: duplicate proof source: {archived}")
        _, contents = read_member(archive, re.escape(archived))
        sources[archived] = hashlib.sha256(contents).hexdigest()
    expected = proof_identity(owner=label, engine=proof.engine, sources=sources, features=proof.features,
                              tools=proof.tools, properties=proof.properties)
    check_receipt(receipt, expected)
    return {"member": name, "candidate_sha256": receipt["candidate_sha256"]}


def ci_witnesses(media):
    return {
        **BASE_WITNESSES,
        **{label: ("simulation", (SIM_MANIFEST,)) for label in SIM_CASES.keys() | media.keys()},
        **{label: ("simulation", (contract.member,)) for label, contract in REGIONAL_SIMULATIONS.items()},
    }


def read_witness(archive, pattern, label, workspace, selectors=()):
    name, raw = read_member(archive, pattern)
    witness = json.loads(raw, object_pairs_hook=unique_object)
    require(isinstance(witness, (dict, list)) and witness, f"empty witness: {name}")
    evidence = {"member": name, "sha256": hashlib.sha256(raw).hexdigest()}
    if pattern in (SIM_MANIFEST, REGIONAL_MANIFEST):
        if label in REGIONAL_SIMULATIONS:
            evidence.update(check_regional_manifest(label, witness, workspace, name))
        else:
            runtime = simulation_runtime(witness, label, workspace, name)
            evidence["runtime_sha256"] = runtime
            if label in SIM_CASES:
                same_keys(SIM_CASES[label], {case["case"] for case in witness["cases"]}, f"{label} cases")
        if selectors:
            evidence["media"] = media_matches(label, witness, selectors, evidence["runtime_sha256"])
    elif label == CATALOG_OWNER:
        evidence["projection"] = catalog_projection(archive, witness)
    return evidence


def simulation_runtime(manifest, label, workspace, name):
    owner = SIM_REPLAY_TARGETS.get(label, "//:replay")
    proof = manifest["proof"]
    inputs = proof["inputs"]
    identity = json.dumps({"owner": owner, "inputs": inputs}, sort_keys=True).encode()
    roles = {"simulator", "runner", "python"}
    if owner == "//:replay":
        roles.add("incident_cli")
    require(manifest["version"] == 7 and manifest["status"] == "passed" and manifest["replay_target"] == owner
            and inputs.keys() == roles and all(SHA256.fullmatch(value) for value in inputs.values())
            and inputs["runner"] == sha256(workspace / "tools/run-simulations.py")
            and proof["sha256"] == hashlib.sha256(identity).hexdigest(),
            f"stale or incomplete simulation result: {name}")
    seed = REGIONAL_SIMULATIONS[label].seed if label in REGIONAL_SIMULATIONS else None
    selection = manifest["selection"]
    require(selection["from_seed"] == seed and selection["seeds"] == 1 and selection["run_skipped"] is False
            and selection["history_search"] == "off" and manifest["input"] is None and manifest["history"] is None
            and manifest["settings"].keys() <= {"RUST_LOG"},
            f"{label}: expected the authored nominal selection")
    records = manifest["cases"]
    require(isinstance(records, list) and records, f"{label}: invalid case records")
    cases = unique_object((case["case"], case) for case in records)
    if label == SIM_PACKAGE + "media_fast" or owner != "//:replay":
        require(not selection["filter"] and not selection["exact"], f"{label}: unexpected simulation filter")
    elif label in REGIONAL_SIMULATIONS and (prefix := REGIONAL_SIMULATIONS[label].case_prefix):
        require(selection["filter"] == prefix and not selection["exact"]
                and all(case.startswith(prefix) for case in cases), f"{label}: expected regional prefix {prefix}")
    else:
        require(selection["exact"] and list(cases) == [selection["filter"]], f"{label}: expected one exact case")
    for case, record in cases.items():
        require(case and record["status"] == "passed" and record["failure"] is None
                and record["exit_status"] == 0 and "evidence_error" not in record
                and record["seed"] == seed and record["seed_selection"] == ("authored-default" if seed is None else "explicit"),
                f"{label}: {case}: expected a passing simulation case with the authored seed")
    return proof["sha256"]


def check_retained(tests):
    runtimes = {}
    for test in tests:
        evidence = test.get("evidence")
        if not evidence:
            continue
        label = test["label"]
        if "archive_digest" in test:
            require(test["archive_digest"] == evidence["sha256"], f"{label}: archive digest disagrees with BEP")
        for member in evidence.get("members", [evidence]):
            if "runtime_sha256" in member:
                owner = SIM_REPLAY_TARGETS.get(label, "//:replay")
                digest = member["runtime_sha256"]
                require(runtimes.setdefault(owner, digest) == digest, f"{label}: runtime mismatch for {owner}")


def archive_path(label, outputs, workspace):
    uri = outputs.get(ZIP_OUTPUT)
    require(bool(uri), f"{label}: missing archived output URI")
    package, target = label.removeprefix("//").split(":", 1)
    relative = Path("bazel-testlogs") / package / target / "test.outputs/outputs.zip"
    local = workspace / relative
    require(file_path(uri).resolve() == local.resolve() and local.is_file(),
            f"{label}: archive URI does not identify its retained test output: {uri}")
    return uri, relative, local


def require_archive_members(archive, label):
    names = archive.namelist()
    require(len(set(names)) == len(names), f"{label}: duplicate archive members")
    require(any(not item.is_dir() and item.file_size for item in archive.infolist()), f"{label}: empty archive")


def test_evidence(label, outputs, workspace, proofs, witnesses, selectors):
    uri, relative, local = archive_path(label, outputs, workspace)
    with ZipFile(local) as archive:
        require_archive_members(archive, label)
        if label in proofs:
            engine = proofs[label].engine
            members = [read_proof(archive, label, proofs[label], workspace)]
        else:
            engine, patterns = witnesses[label]
            members = [read_witness(archive, pattern, label, workspace, selectors) for pattern in patterns]
    return {"engine": engine, "uri": uri, "artifact_path": relative.as_posix(), "sha256": sha256(local),
            "members": members}


def check(path, candidate, invocation_id, workspace, *, proofs=PROOFS, witnesses=None,
          required_checks=REQUIRED_CHECKS):
    require(re.fullmatch(r"[0-9a-f]{40}", candidate) and str(UUID(invocation_id)) == invocation_id,
            "expected a candidate Git SHA and canonical invocation UUID")
    workspace = workspace.resolve()
    events = read_events(path)
    labels, start, finish, fingerprint = invocation(events, candidate, invocation_id, workspace)
    media = {}
    if witnesses is None:
        media = media_requirements(workspace)
        witnesses = ci_witnesses(media)
        required_checks = required_checks | {MEDIA_LINT}
    required = proofs.keys() | witnesses.keys()
    excluded = (required | required_checks) - set(labels)
    require(not excluded, f"excluded required evidence owners: {sorted(excluded)}")
    tests = []
    evidence_uris = set()
    for entry, outputs in test_runs(events, labels, start, finish):
        label = entry["label"]
        if label in required:
            evidence = test_evidence(label, outputs, workspace, proofs, witnesses, media.get(label, ()))
            require(evidence["uri"] not in evidence_uris, f"{label}: duplicate evidence archive URI")
            evidence_uris.add(evidence["uri"])
            entry["evidence"] = evidence
        tests.append(entry)
    check_retained(tests)
    return {"schema": 1, "candidate": candidate, "workspace_fingerprint": fingerprint,
            "invocation_id": invocation_id, "config": CONFIG, "tests": tests}


def test_runs(events, labels, start, finish, *, fresh_local=False):
    completed = configuration_graph(events, labels)
    if fresh_local:
        require(len(completed) == len(labels), "expected one configuration per local evidence owner")
    results = results_by_configuration(events, completed, "testResult")
    summaries = results_by_configuration(events, completed, "testSummary")
    for label, config in sorted(completed):
        result, summary = results[label, config], summaries[label, config]
        mode = execution_mode(result, summary, start, finish, label)
        if fresh_local:
            require(mode == "executed" and result.get("executionInfo", {}).get("strategy") != "remote",
                    f"{label}: expected a fresh local test result")
        outputs = unique_object((entry["name"], entry.get("uri")) for entry in result["testActionOutput"])
        log = outputs.get("test.log")
        require(log and [entry.get("uri") for entry in summary["passed"]] == [log],
                f"{label}: result and summary test logs do not agree")
        entry = {"label": label, "configuration": config, "mode": mode, "log_uri": log}
        for output in result["testActionOutput"]:
            if output["name"] == ZIP_OUTPUT and "digest" in output:
                entry["archive_digest"] = output["digest"]
        yield entry, outputs


def catalog_projection(archive, witness):
    projection = witness["projection"]
    initial, current = projection["initial_revision"], projection["current_revision"]
    publication = projection["publication_id"]
    require(type(witness["schema"]) is int and witness["schema"] == 1
            and type(initial) is int and type(current) is int and 0 < initial < current
            and isinstance(publication, str) and publication.strip(),
            "invalid catalog first-publication projection")
    schedule = witness["schedule"]
    actions = [step["action"] for step in schedule]
    order = ("initial_page_1", "publish_first", "initial_page_2", "periodic_requery", "query_page_1", "query_page_2")
    require(all(actions.count(action) == 1 for action in order), "missing or duplicate catalog first-publication action")
    positions = [actions.index(action) for action in order]
    lost = [i for i, action in enumerate(actions) if action in {"lose_wake", "coalesce_wake"}]
    require(actions[0] == "init" and positions == sorted(positions) and positions[-1] == len(actions) - 1
            and len(lost) == 1 and positions[1] < lost[0] < positions[3] and "deliver_wake" not in actions,
            "catalog schedule did not recover the missed first publication")
    for index, rows in ((positions[2], []), (positions[-1], ["publisher"])):
        live = schedule[index]["state"]["live"]
        require(len(live) == 2 and live[0]["rows"] == [] and live[1]["rows"] == rows,
                "catalog first-publication visibility does not match the completed cut")
    wire = {name: hashlib.sha256(read_member(archive, re.escape(name))[1]).hexdigest() for name in CATALOG_WIRE}
    require(projection["wire"] == wire, "catalog first-publication wire digests do not match retained frames")
    return projection


def check_regional_manifest(label, manifest, workspace, name):
    contract = REGIONAL_SIMULATIONS[label]
    runtime = simulation_runtime(manifest, label, workspace, name)
    cases = {case["case"]: case for case in manifest["cases"]}
    require(contract.case in cases,
            f"{label}: expected regional case {contract.case}")
    reached = cases[contract.case].get("reached", [])
    require(isinstance(reached, list) and all(isinstance(claim, str) and claim for claim in reached)
            and len(reached) == len(set(reached)), f"{label}: {contract.case}: invalid reached token array")
    for claim in contract.claims:
        if claim not in reached:
            raise MissingRegionalClaim(label, contract.case, claim)
    return {"case": contract.case, "reached": reached, "runtime_sha256": runtime}


def missing_claim_control(manifest, workspace, name):
    derived = deepcopy(manifest)
    case_name = REGIONAL_SIMULATIONS[MISSING_CLAIM_OWNER].case
    record = next(record for record in derived["cases"] if record["case"] == case_name)
    record["reached"].remove(MISSING_CLAIM_TOKEN)
    try:
        check_regional_manifest(MISSING_CLAIM_OWNER, derived, workspace, name)
    except MissingRegionalClaim as error:
        require(error.claim == MISSING_CLAIM_TOKEN, f"wrong missing-claim control rejection: {error}")
        return str(error)
    raise ReceiptError(f"missing-claim control accepted removal of {MISSING_CLAIM_TOKEN}")


def check_regional(path, workspace, *, exercise_missing_claim_control=False):
    workspace = workspace.resolve()
    events = read_events(path)
    invocation_id, labels, start, finish = local_stage_invocation(events, workspace, REGIONAL_SUITE, REGIONAL_OWNERS)
    tests = []
    archive_paths = set()
    control = None
    for entry, outputs in test_runs(events, labels, start, finish, fresh_local=True):
        label = entry["label"]
        uri, relative, local = archive_path(label, outputs, workspace)
        resolved = local.resolve()
        require(resolved not in archive_paths, f"{label}: duplicate evidence archive path")
        archive_paths.add(resolved)
        with ZipFile(local) as archive:
            require_archive_members(archive, label)
            simulation = REGIONAL_SIMULATIONS.get(label)
            pattern = simulation.member if simulation else r"catalog_watch_replay\.json"
            name, raw = read_member(archive, pattern)
            witness = json.loads(raw, object_pairs_hook=unique_object)
            if simulation:
                detail = check_regional_manifest(label, witness, workspace, name)
                if label == MISSING_CLAIM_OWNER and exercise_missing_claim_control:
                    control = missing_claim_control(witness, workspace, name)
            else:
                detail = {"projection": catalog_projection(archive, witness)}
        entry["evidence"] = {"uri": uri, "artifact_path": relative.as_posix(), "sha256": sha256(local),
                             "member": name, "member_sha256": hashlib.sha256(raw).hexdigest(), **detail}
        tests.append(entry)
    check_retained(tests)
    report = {"schema": 1, "stage": REGIONAL_STAGE, "invocation_id": invocation_id, "tests": tests}
    if exercise_missing_claim_control:
        require(control is not None, "missing regional negative control")
        report["missing_claim_control"] = control
    return report


class MissingMediaClaim(ReceiptError):
    def __init__(self, label, case, selector):
        super().__init__(f"{label}: {case}: missing media claim {selector['predicate']} "
                         f"({selector['direction']}/{selector['path']}/{selector['grade']})")
        self.selector = selector


def media_matches(label, manifest, selectors, runtime):
    records = unique_object((record["case"], record) for record in manifest["cases"])
    matched = []
    for case, selector, minimum in selectors:
        record = records.get(case, {})
        receipt = record.get("media_receipt", {})
        if not (record.get("status") == "passed" and record.get("failure") is None
                and "evidence_error" not in record and receipt.get("version") == 1
                and receipt.get("runtime_sha256") == runtime):
            raise MissingMediaClaim(label, case, selector)
        matches = [claim for claim in receipt.get("claims", [])
                   if type(claim) is dict and claim.keys() == selector.keys() | {"sample_min_frames"}
                   and all(claim[key] == value for key, value in selector.items())
                   and type(claim["sample_min_frames"]) is int and claim["sample_min_frames"] >= minimum]
        if not matches:
            raise MissingMediaClaim(label, case, selector)
        matched.append((case, one(matches, f"{label}: {case}: {selector['predicate']} witness")))
    return matched


def media_missing_claim_control(label, manifest, selectors, runtime, case, claim):
    derived = deepcopy(manifest)
    record = next(record for record in derived["cases"] if record["case"] == case)
    record["media_receipt"]["claims"].remove(claim)
    try:
        media_matches(label, derived, selectors, runtime)
    except MissingMediaClaim as error:
        require(error.selector == {key: value for key, value in claim.items() if key != "sample_min_frames"},
                f"wrong media control rejection: {error}")
        return str(error)
    raise ReceiptError(f"missing-claim control accepted removal of {claim['predicate']}")


def media_requirements(workspace):
    from media_qualification import required_witnesses

    return required_witnesses(workspace / "crates/pulsebeam-simulator/qualification.tsv")


def check_media(path, workspace, *, exercise_missing_claim_control=False):
    workspace = workspace.resolve()
    selectors = media_requirements(workspace)
    require(selectors and any(selector["grade"] == "decoded" for specs in selectors.values()
                              for _, selector, _ in specs), "missing decoded qualification requirements")
    events = read_events(path)
    invocation_id, labels, start, finish = local_stage_invocation(
        events, workspace, MEDIA_SUITE, selectors.keys() | {MEDIA_LINT},
    )
    tests = []
    control = None
    for entry, outputs in test_runs(events, labels, start, finish, fresh_local=True):
        label = entry["label"]
        if label != MEDIA_LINT:
            uri, relative, local = archive_path(label, outputs, workspace)
            with ZipFile(local) as archive:
                require_archive_members(archive, label)
                name, raw = read_member(archive, SIM_MANIFEST)
            manifest = json.loads(raw, object_pairs_hook=unique_object)
            runtime = simulation_runtime(manifest, label, workspace, name)
            matched = media_matches(label, manifest, selectors[label], runtime)
            if exercise_missing_claim_control and control is None:
                decoded = next(((case, item) for case, item in matched if item["grade"] == "decoded"), None)
                if decoded:
                    control = media_missing_claim_control(label, manifest, selectors[label], runtime, *decoded)
            entry["evidence"] = {"uri": uri, "artifact_path": relative.as_posix(), "sha256": sha256(local),
                                 "member": name, "member_sha256": hashlib.sha256(raw).hexdigest(),
                                 "runtime_sha256": runtime, "reached": matched}
        tests.append(entry)
    check_retained(tests)
    report = {"schema": 1, "stage": MEDIA_STAGE, "invocation_id": invocation_id, "tests": tests}
    if exercise_missing_claim_control:
        require(control is not None, "missing decoded media negative control")
        report["missing_claim_control"] = control
    return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--stage", choices=("ci", REGIONAL_STAGE, MEDIA_STAGE, "native-release", "cost"), default="ci")
    parser.add_argument("--bep", type=Path)
    parser.add_argument("--artifacts", type=Path)
    parser.add_argument("--cost-scope", type=Path, help="independently reviewed scope for cost (or PB_QA_COST_SCOPE)")
    parser.add_argument("--candidate")
    parser.add_argument("--invocation-id")
    parser.add_argument("--workspace", type=Path, default=Path(os.environ.get("BUILD_WORKSPACE_DIRECTORY", Path.cwd())))
    parser.add_argument("--report", type=Path)
    parser.add_argument("--exercise-missing-claim-control", action="store_true")
    args = parser.parse_args()
    if args.stage in {"native-release", "cost"}:
        if args.artifacts is None or args.bep is not None:
            parser.error(f"{args.stage} requires --artifacts instead of --bep")
    elif args.bep is None or args.artifacts is not None:
        parser.error("this stage requires --bep instead of --artifacts")
    if args.cost_scope is not None and args.stage != "cost":
        parser.error("--cost-scope applies only to cost")
    if args.stage == "ci":
        if not (args.candidate and args.invocation_id and args.report):
            parser.error("CI requires --candidate, --invocation-id and --report")
    elif args.candidate is not None or args.invocation_id is not None:
        parser.error("--candidate and --invocation-id apply only to CI")
    if args.exercise_missing_claim_control and args.stage not in {REGIONAL_STAGE, MEDIA_STAGE}:
        parser.error("--exercise-missing-claim-control requires a local histories or media stage")
    try:
        if args.stage == "native-release":
            from release_qa_evidence import check_release

            report = check_release(args.artifacts, args.workspace)
        elif args.stage == "cost":
            from qa_cost import SCOPE_ENV, check_cost

            scope_file = os.environ.get(SCOPE_ENV)
            scope = args.cost_scope or (Path(scope_file) if scope_file else None)
            report = check_cost(args.artifacts, scope, args.workspace)
        elif args.stage == "ci":
            report = check(args.bep, args.candidate, args.invocation_id, args.workspace)
        else:
            checker = check_regional if args.stage == REGIONAL_STAGE else check_media
            report = checker(args.bep, args.workspace,
                             exercise_missing_claim_control=args.exercise_missing_claim_control)
        if args.report is not None:
            with args.report.open("x") as stream:
                json.dump(report, stream, sort_keys=True, indent=2)
                stream.write("\n")
    except (BadZipFile, KeyError, OSError, RuntimeError, TypeError, ValueError, re.error, subprocess.CalledProcessError) as error:
        print(f"QA evidence rejected: {error}", file=sys.stderr)
        return 1
    if args.exercise_missing_claim_control:
        print(f"Missing-claim control rejected: {report['missing_claim_control']}")
    suffix = f": {args.report}" if args.report is not None else ""
    if args.stage == "cost":
        medians = {name: item["warm_median_seconds"] for name, item in report["workloads"].items()}
        print(f"QA cost evidence checked{suffix}")
        print(json.dumps({"warm_median_seconds": medians, "checker_profile": report["checker_profile"]}, sort_keys=True))
    else:
        print(f"QA evidence checked for {len(report['tests'])} configured tests{suffix}")
    return 0


if __name__ == "__main__":
    # CI invokes the script directly; Bazel supplies the same module via media_qualification_lib.
    sys.path.append(str(Path(__file__).resolve().parents[1] / "crates/pulsebeam-simulator/scripts"))
    sys.exit(main())
