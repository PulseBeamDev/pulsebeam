"""Check the complete CI test invocation and index its retained evidence."""

import argparse
from collections import defaultdict
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import sys
from urllib.parse import unquote, urlsplit
from uuid import UUID
from zipfile import BadZipFile, ZipFile

from proof_receipt import check_receipt, proof_identity, require


SUITE = "//:test"
CONFIG = "nativelink"
NATIVELINK_ENDPOINT = "grpc://127.0.0.1:50051"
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
VERUS_TOOLS = {"commit": "1ce6a59bd72713cf486a7660097fe5ac57519617", "rustc": f"1.100.0-{TRIPLE}",
               "solver": "Z3 4.16.0", "verus": "0.2026.11.22.1ce6a59"}


def verus(source, property_name):
    return Proof("verus", (source,), VERUS_FLAGS, VERUS_TOOLS, (property_name,))


def tlc(sources, config, properties, *, check_deadlock=True, archived_sources=()):
    return Proof("tlc", sources, ("bfs", "workers=1", "fp=0", f"check_deadlock={check_deadlock}"),
                 {"tlc": "2.19 (5a47802)"}, properties, config, archived_sources)


def rtp_packet(harness, unwind, claims):
    return Proof("kani", ("crates/pulsebeam-transport/tests/fuzz/rtp_bounds_proof.rs",
                           "crates/pulsebeam-transport/src/dtls_srtp/packet.rs"),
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
ASSEMBLY = "agents/pulsebeam-agent-core/"
# Pin evidence owners and claims, not the test inventory. Bazel supplies the latter in the BEP.
PROOFS = {
    "//agents/pulsebeam-agent-core:session_effect_transition_proof": Proof(
        "verus", (ASSEMBLY + "src/session_effect.rs", ASSEMBLY + "qa/session_effect_proof.rs"),
        VERUS_FLAGS, VERUS_TOOLS, (
            "session_effect_step: generation and operation fences, installation credit, partial/coalesced evaluation, cutoff and stable repair descent",
        )),
    "//tools:kani_host_contract": Proof("kani", ("tools/kani/host_proof.rs", SERIAL_SOURCE),
        ("--harness", "extend_across_wrap", *KANI_FLAGS, *KANI_TARGET, "unwind=4"), KANI_TOOLS,
        ("extend_across_wrap: assertion: extension preserves consecutive coordinates",
         "extend_across_wrap: cover: sequence wrap reached")),
    "//crates/pulsebeam-core:fabric_projection_bits": Proof("kani", (
        "crates/pulsebeam-core/qa/fabric_projection_proof.rs",
        "crates/pulsebeam-core/src/fabric/packet/negotiation.rs",
        "crates/pulsebeam-core/src/fabric/wan/window_bits.rs"),
        (*KANI_FLAGS, *KANI_TARGET, "required_bits", "window_coordinates", "window_policy"), KANI_TOOLS,
        ("required_bits: exact required capability intersection", "required_bits: highest bit supported",
         "required_bits: highest required bit unknown", "window_coordinates: exact aligned window start",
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
        "SRTCP refuses at or above terminal without calling the writer",
        "SRTCP increments once on successful write only",
        "SRTCP last permitted success requested",
        "SRTCP terminal success requested",
        "SRTCP above-terminal success requested",
        "SRTCP permitted writer refusal requested",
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
        "control allow-terminal fails only: SRTCP refuses at or above terminal without calling the writer",
        "control count-refusal fails only: SRTCP increments once on successful write only",
        "control ignore-window-half fails only: WAN requires the aligned original-index half and preserves the full index",
        "control do-not-spend fails only: WAN accepted originals are distinct for one transmit owner",
        "control accept-short fails only: WAN only exact success commits and only definite zero returns the same pending item",
    )),
    "//crates/pulsebeam-transport:packet_sequence_proof": Proof("kani", (
        "crates/pulsebeam-transport/tests/fuzz/sequence_proof.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/packet.rs",
        "crates/pulsebeam-transport/tests/fuzz/sequence_predicate.rs"),
        ("--harness", "rtp_sequence_byte_order", *KANI_FLAGS, "--unwind", "4", *KANI_TARGET), KANI_TOOLS,
        ("RTP sequence octets match network order", "truncated RTP header is rejected",
         "distinct sequence octets reached")),
    "//crates/pulsebeam-transport:rtcp_compound_iteration_proof": Proof("kani", (
        "crates/pulsebeam-transport/tests/fuzz/rtcp_compound_proof.rs",
        "crates/pulsebeam-transport/src/dtls_srtp/packet.rs"),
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
    "//agents/pulsebeam-agent-core:data_assembly_proof": Proof("kani", (
        ASSEMBLY + "qa/data_assembly_proof.rs", ASSEMBLY + "src/data_v1.rs", ASSEMBLY + "src/data_v1/assembly.rs"),
        (*KANI_FLAGS, "--unwind", "6", *KANI_TARGET, "exact_completion", "placement_and_credit"), KANI_TOOLS,
        ("only an exact live assembly moves bytes and creates the matching receipt",
         "a completed slot cannot issue a second receipt", "a complete 64-fragment receipt is reachable",
         "unreliable completion is reachable", "one valid fragment missing on a live expectation",
         "exact expiry is reachable", "only a new valid fragment changes the indexed byte range and bit",
         "every fragment has one distinct bit and its exact wire-offset span",
         "unit and byte admission are exact without wrapping", "fresh fragment placement", "identical replay",
         "conflicting replay", "last full-size fragment", "exact credit fill", "one unit of credit over limit")),
    "//crates/pulsebeam-clock:affine_time_proof": Proof("rational", tuple(
        f"crates/pulsebeam-clock/{path}" for path in (
            "qa/affine_time_proof.py", "src/domain/affine_time.vectors", "src/domain.rs",
            "src/domain/affine.rs", "src/domain/affine_time_tests.rs", "src/domain/calibration.rs",
            "src/domain/timeline.rs", "src/lib.rs", "src/time.rs")),
        ("finite-grid-v1", "seed=0xaff11e"), {"python-fractions": "3.12.11"},
        ("signed affine floor and Euclidean residue, including wide products and checked overflow",
         "latest inverse on plateaux, residual in gaps, exact slew crossing and ties",
         "exchange, source-to-local and RTP error intervals enclose their stated input errors",
         "reject truncate-negative-half-tie and floor-source-drift-underbounds")),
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
        "Ledger::conservation: arbitrary history conservation of fresh slots, pending work and principal-local pins"),
    "//crates/pulsebeam:node_connection_capacity": verus(
        "crates/pulsebeam/src/control/controller/capacity.rs",
        "allows_connection: one more physical connection fits iff the current sum is below the cap"),
    "//crates/pulsebeam:partition_hold_capacity": verus(
        "crates/pulsebeam/src/control/room/holds.rs",
        "replace_hold: exact disjoint live/reserved-only deltas and strict partition capacity"),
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
        "Transit::install: affine move, registration-gated install, and generation fencing"),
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
    "//crates/pulsebeam:transport_conformance",
    "//crates/pulsebeam:unit_tests",
    "//crates/pulsebeam-clock:unit_tests",
    "//crates/pulsebeam-core:core_wire_values",
    "//crates/pulsebeam-core:unit_tests",
    "//crates/pulsebeam-link:unit_tests",
    "//crates/pulsebeam-membership:unit_tests",
    "//crates/pulsebeam-rtc:negotiation_offer_boundary",
    "//crates/pulsebeam-rtc:unit_tests",
    "//crates/pulsebeam-transport:unit_tests",
    "//server/auth:contract",
    "//tools:qa_evidence_contract",
    "//tools:workflow_contract",
}
SIM_REPLAY_TARGETS = {
    "//crates/pulsebeam-simulator:media_fast": "//:replay",
    "//crates/pulsebeam-simulator:membership_fast": "//crates/pulsebeam-simulator:membership_replay",
    "//crates/pulsebeam-simulator:node_capacity_replay": "//:replay",
    "//crates/pulsebeam-simulator:regional_replay_contract": "//:replay",
    "//crates/pulsebeam-simulator:regional_discovery_reconnect": "//:replay",
}
WITNESSES = {
    "//crates/pulsebeam:catalog_watch_contract": ("tlc/rust-owner-replay", (r"catalog_watch_replay\.json",)),
    "//crates/pulsebeam-rtc:sctp_lifetime_proof": ("finite-enumeration+rust-owner-witnesses", (
        r"proof_receipt\.json",
    )),
    "//crates/pulsebeam-transport:association_transport_transitions": ("rust-typed-transitions", (
        r"transport-transitions\.json",
    )),

    "//crates/pulsebeam-simulator:media_fast": ("simulation", (SIM_MANIFEST,)),
    "//crates/pulsebeam-simulator:membership_fast": ("simulation", (SIM_MANIFEST,)),
    "//crates/pulsebeam-simulator:node_capacity_replay": ("simulation", (SIM_MANIFEST,)),
    "//crates/pulsebeam-simulator:regional_replay_contract": ("simulation", (REGIONAL_MANIFEST,)),
    "//crates/pulsebeam-simulator:regional_discovery_reconnect": ("simulation", (SIM_MANIFEST,)),
    "//crates/pulsebeam-simulator:admission_refinement": ("simulation/tlc", (
        r"owner-witness\.json", r"model-trace\.json", r"rtc-install-witness\.json", r"quic-install-witness\.json",
    )),
    "//agents/pulsebeam-agent-quic:data_receipt_contract": ("simulation", (r"data-receipts\.json",)),
    "//apps/meet:bombadil_contract": ("bombadil", (r"lobby\.json", r"inverted\.json", r"missing-premise\.json")),
    "//agents/pulsebeam-agent-web:web_runtime_browser": ("browser", ()),
    "//agents/pulsebeam-agent-web:meet_product_browser": ("browser", ()),
}

SINGLETONS = {
    "started": "started", "buildMetadata": "buildMetadata", "workspaceStatus": "workspaceStatus",
    "optionsParsed": "optionsParsed", "pattern": "expanded", "buildFinished": "finished",
}
EVENTS = SINGLETONS.keys() | {"configuration", "targetConfigured", "targetCompleted", "testSummary", "testResult"}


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
    require(not any(arg.startswith(("--test_tag_filters=", "--test_size_filters=", "--test_timeout_filters=",
                                    "--test_lang_filters=", "--test_filter=")) and arg.split("=", 1)[1]
                    for arg in options), "BEP used an excluded-test filter")
    pattern = one(events["pattern"], "test selection")
    require(pattern["id"]["pattern"]["pattern"] == [SUITE], f"expected only {SUITE}")
    expansion = one(info["pattern"]["testSuiteExpansions"], "root test suite expansion")
    labels = expansion["testLabels"]
    require(expansion["suiteLabel"] == SUITE and labels and len(labels) == len(set(labels)),
            "missing, empty or duplicate root test suite expansion")
    selected = [child["targetConfigured"]["label"] for child in pattern["children"] if "targetConfigured" in child]
    require(len(selected) == len(set(selected)), "duplicate target in test pattern")
    same_keys(labels, selected, "announced configurations vs suite expansion")
    start, finish = int(started["startTimeMillis"]), int(finished["finishTimeMillis"])
    require(0 < start <= finish, "invalid BEP invocation interval")
    return labels, start, finish, fingerprint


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


def read_witness(archive, pattern, label, workspace):
    name, raw = read_member(archive, pattern)
    witness = json.loads(raw, object_pairs_hook=unique_object)
    require(isinstance(witness, (dict, list)) and witness, f"empty witness: {name}")
    evidence = {"member": name, "sha256": hashlib.sha256(raw).hexdigest()}
    if label in SIM_REPLAY_TARGETS:
        proof = witness["proof"]
        owner = SIM_REPLAY_TARGETS[label]
        inputs = proof["inputs"]
        identity = json.dumps({"owner": owner, "inputs": inputs}, sort_keys=True).encode()
        require(witness["status"] == "passed" and witness["cases"] and witness["replay_target"] == owner
                and inputs["runner"] == sha256(workspace / "tools/run-simulations.py")
                and proof["sha256"] == hashlib.sha256(identity).hexdigest(),
                f"stale or incomplete simulation result: {name}")
        evidence["runtime_sha256"] = proof["sha256"]
    return evidence


def test_evidence(label, outputs, workspace, proofs, witnesses):
    uri = outputs.get(ZIP_OUTPUT)
    require(bool(uri), f"{label}: missing archived output URI")
    package, target = label.removeprefix("//").split(":", 1)
    relative = Path("bazel-testlogs") / package / target / "test.outputs/outputs.zip"
    local = workspace / relative
    require(file_path(uri).resolve() == local.resolve() and local.is_file(),
            f"{label}: archive URI does not identify its retained test output: {uri}")
    with ZipFile(local) as archive:
        names = archive.namelist()
        require(len(set(names)) == len(names), f"{label}: duplicate archive members")
        require(any(not item.is_dir() and item.file_size for item in archive.infolist()), f"{label}: empty archive")
        if label in proofs:
            engine = proofs[label].engine
            members = [read_proof(archive, label, proofs[label], workspace)]
        else:
            engine, patterns = witnesses[label]
            members = [read_witness(archive, pattern, label, workspace) for pattern in patterns]
    return {"engine": engine, "uri": uri, "artifact_path": relative.as_posix(), "sha256": sha256(local),
            "members": members}


def check(path, candidate, invocation_id, workspace, *, proofs=PROOFS, witnesses=WITNESSES,
          required_checks=REQUIRED_CHECKS):
    require(re.fullmatch(r"[0-9a-f]{40}", candidate) and str(UUID(invocation_id)) == invocation_id,
            "expected a candidate Git SHA and canonical invocation UUID")
    workspace = workspace.resolve()
    events = read_events(path)
    labels, start, finish, fingerprint = invocation(events, candidate, invocation_id, workspace)
    required = proofs.keys() | witnesses.keys()
    excluded = (required | required_checks) - set(labels)
    require(not excluded, f"excluded required evidence owners: {sorted(excluded)}")
    completed = configuration_graph(events, labels)
    results = results_by_configuration(events, completed, "testResult")
    summaries = results_by_configuration(events, completed, "testSummary")
    tests = []
    evidence_uris = set()
    for label, config in sorted(completed):
        result, summary = results[label, config], summaries[label, config]
        mode = execution_mode(result, summary, start, finish, label)
        outputs = unique_object((entry["name"], entry.get("uri")) for entry in result["testActionOutput"])
        log = outputs.get("test.log")
        require(log and [entry.get("uri") for entry in summary["passed"]] == [log],
                f"{label}: result and summary test logs do not agree")
        entry = {"label": label, "configuration": config, "mode": mode, "log_uri": log}
        if label in required:
            evidence = test_evidence(label, outputs, workspace, proofs, witnesses)
            require(evidence["uri"] not in evidence_uris, f"{label}: duplicate evidence archive URI")
            evidence_uris.add(evidence["uri"])
            entry["evidence"] = evidence
        tests.append(entry)
    return {"schema": 1, "candidate": candidate, "workspace_fingerprint": fingerprint,
            "invocation_id": invocation_id, "config": CONFIG, "tests": tests}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bep", required=True, type=Path)
    parser.add_argument("--candidate", required=True)
    parser.add_argument("--invocation-id", required=True)
    parser.add_argument("--workspace", type=Path, default=Path(os.environ.get("BUILD_WORKSPACE_DIRECTORY", Path.cwd())))
    parser.add_argument("--report", required=True, type=Path)
    args = parser.parse_args()
    try:
        report = check(args.bep, args.candidate, args.invocation_id, args.workspace)
        with args.report.open("x") as stream:
            json.dump(report, stream, sort_keys=True, indent=2)
            stream.write("\n")
    except (BadZipFile, KeyError, OSError, RuntimeError, TypeError, ValueError) as error:
        print(f"QA evidence rejected: {error}", file=sys.stderr)
        return 1
    print(f"QA evidence checked for {len(report['tests'])} configured tests: {args.report}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
