"""Qualify replacement induction and the stable executable finite edge export."""

from dataclasses import replace
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys

from checked_proof import Claim, require, run_claim


INDUCTION = Claim(
    owner="//crates/pulsebeam:replacement_invariant_proof",
    source_path="crates/pulsebeam/qa/admission/replacement_relation.rs",
    function="replacement_induction",
    function_mode="proof",
    spec_checks=("EDGE_LABEL_COUNT",),
    proof_checks=(
        "abort_after_retirement", "edge_domain_valid", "edge_history_contains", "edge_label_covers",
        "edge_pair_characterize", "edge_pair_injective", "edge_pin_injective",
        "edge_retirement_injective", "edge_state_injective",
    ),
    exec_checks=(
        "edge_accounted", "edge_apply", "edge_clear", "edge_complete", "edge_find_slot",
        "edge_init", "edge_issue", "edge_issued", "edge_issued_key", "edge_isset",
        "edge_label", "edge_mark", "edge_next", "edge_owner_mark", "edge_revalidated", "edge_selected",
        *(f"Edge{name}::{method}" for name in (
            "Action", "Batch", "Installation", "Reservation", "Retirement", "Selection", "Stamp", "State",
        ) for method in ("clone", "eq", "assert_fields_are_eq", "fmt")),
    ),
    source_attributes=("#[trigger]", "#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]"),
    postcondition="replacement_safe(d, post),",
    false_postcondition="replacement_safe(d, post) && post.live.contains(post.current),",
    property_name="initialization, arbitrary-step preservation, and install retirement provenance",
    domain="one endpoint; arbitrary nonempty eligible peer, cutoff part and candidate sets; unbounded natural attempt, revision and generation identities",
    trust=("pinned vstd Set and Map specifications", "authorized offer and matching issued cutoff outcomes are abstract inputs; no physical I/O or progress proof"),
)

EDGE_VIEW = replace(
    INDUCTION,
    owner="//crates/pulsebeam:replacement_edge_view",
    function="edge_next",
    function_mode="exec",
    proof_checks=(*INDUCTION.proof_checks, INDUCTION.function),
    exec_checks=tuple(name for name in INDUCTION.exec_checks if name != "edge_next"),
    postcondition="edge_decoded(out) == finite_step(edge_state(s), edge_action(a)),",
    false_postcondition="edge_decoded(out) == finite_step(edge_state(s), edge_action(a)) && out.is_some(),",
    property_name="exact labelled successors including disabled labels and self-loops; matching Init, unique state and label encodings",
    domain="replacement-safety-2-1-2: two peers, parts, candidates and attempts; revisions 0..1; generations 0..2; incumbent=0",
    trust=(*INDUCTION.trust, "stable Verus erasure and Rust graph traversal/serialization; no TLC equivalence claim"),
    qualify_host=True,
)


def key(value):
    return json.dumps(value, separators=(",", ":"), sort_keys=True)


def qualify_export(path):
    graph = json.loads(path.read_text())
    domain = {name: graph[name] for name in (
        "peers", "parts", "candidates", "incumbent", "max_attempts", "max_revision", "max_generation",
    )}
    require(domain == dict(peers=[0, 1], parts=[0, 1], candidates=[1, 2], incumbent=0,
                           max_attempts=2, max_revision=1, max_generation=2), "wrong graph domain")
    require(graph["schema"] == "pulsebeam.replacement-edge-view/v1"
            and graph["domain"] == "replacement-safety-2-1-2", "wrong graph schema")
    states, labels, edges = graph["states"], graph["labels"], graph["edges"]
    require(len({key(s) for s in states}) == len(states), "normalized state collision")
    index = {key(label): i for i, label in enumerate(labels)}
    require(len(index) == len(labels) == 70, "incorrect normalized label alphabet")
    successors = {(pre, label): post for pre, label, post in edges}
    require(len(successors) == len(edges), "duplicate labelled edge")
    require(all(0 <= pre < len(states) and 0 <= label < len(labels) and 0 <= post < len(states)
                for pre, label, post in edges), "invalid edge reference")

    def edge(pre, *label):
        return successors.get((pre, index[key(label)]))

    def advance(pre, *label):
        post = edge(pre, *label)
        require(post is not None and post != pre, f"missing changing edge {pre} {label}")
        return post

    init = graph["init"]
    require(init == 0 and states[init] == dict(
        current=0, live=[0], attempt=0, pending=None, reserved=None, authority_current=False,
        fresh=[0, 1], revisions=[0, 0], generation=0, batch=None, issued=[], retirement=None, installed=None,
    ), "wrong normalized Init")
    first, retry = [1, 0, 1], [1, 0, 2]
    require(edge(init, "Commit") is None and edge(init, "ObserveCutoff", 0, first, True) is None,
            "invalid operations were exported as stutters")
    require(edge(init, "PeerView", 0, True, 0) == init
            and edge(init, "Offer", 1, False) == edge(init, "Offer", 2, False) == init,
            "lost labelled refusals or unchanged peer view")
    stale = advance(init, "PeerView", 1, False, 1)
    require(edge(stale, "Offer", 1, True) == stale and edge(stale, "PeerView", 1, True, 0) is None,
            "lost stale refusal or enabled a backwards revision")

    p = advance(init, "Offer", 1, True)
    q = advance(init, "Offer", 2, True)
    require(p != q and states[p]["pending"] == [1, 0, [0, 0]]
            and states[q]["pending"] == [2, 0, [0, 0]], "candidate identity collapsed")
    p = advance(p, "Reserve")
    require(edge(p, "Commit") is None and edge(p, "RequestCutoff", 0, 2) is None,
            "commit without retirement or generation skip")
    p = advance(p, "RequestCutoff", 0, 1)
    require(edge(p, "ObserveCutoff", 1, first, True) is None, "unissued part observation enabled")
    q = advance(p, "ObserveCutoff", 0, first, True)
    r = advance(p, "ObserveCutoff", 0, first, False)
    require(q != r and states[q]["batch"] == [first, [0], [0], [], False]
            and states[r]["batch"] == [first, [0], [], [0], False], "cutoff outcomes collapsed")
    require(edge(q, "ObserveCutoff", 0, first, False) == q, "duplicate observation is not a labelled stutter")
    r = advance(r, "RequestCutoff", 1, 1)
    r = advance(r, "ObserveCutoff", 1, first, True)
    r = advance(r, "RetryCutoff")
    r = advance(r, "RequestCutoff", 0, 2)
    require(edge(r, "ObserveCutoff", 0, first, True) == edge(r, "ObserveCutoff", 0, first, False) == r,
            "stale generation outcomes lost their labelled self-loops")
    r = advance(r, "ObserveCutoff", 0, retry, True)
    r = advance(r, "RequestCutoff", 1, 2)
    r = advance(r, "ObserveCutoff", 1, retry, True)
    retired = advance(r, "RetirePredecessor")
    invalid = advance(retired, "RevokeAuthority")
    require(edge(invalid, "Commit") is None, "revoked proof did not block commit")
    aborted = advance(invalid, "Abort")
    require(states[aborted]["live"] == [] and states[aborted]["retirement"] == [retry, [0, 1]],
            "abort lost physical retirement evidence")
    later = advance(advance(aborted, "Offer", 2, True), "Reserve")
    installed = advance(later, "Commit")
    require(states[installed]["live"] == [2] and states[installed]["installed"] == [[2, 2], [retry, [0, 1]]],
            "installation collapsed its reservation and retirement identities")
    require(edge(installed, "Offer", 1, False) == installed and edge(installed, "Offer", 1, True) is None,
            "attempt cap filtered the refusal or allowed an out-of-domain increment")

    # Same part, different attempt: a prior completion must not apply to a new request.
    old = advance(advance(p, "RevokeAuthority"), "Abort")
    new = advance(advance(old, "Offer", 2, True), "Reserve")
    new = advance(new, "RequestCutoff", 0, 2)
    require(edge(new, "ObserveCutoff", 0, first, True) == new
            and edge(new, "ObserveCutoff", 0, retry, True) is None,
            "prior issued completion confused with an unissued attempt/generation pair")
    advance(new, "ObserveCutoff", 0, [2, 0, 2], True)
    print(f"qualified reachable graph: {len(states)} states, {len(labels)} labels, {len(edges)} edges")


if __name__ == "__main__":
    exporting = "--erased" in sys.argv[1:]
    run_claim(EDGE_VIEW if exporting else INDUCTION)
    if exporting:
        graph = Path(os.environ["TEST_TMPDIR"]) / "replacement-edge-view.json"
        qualify_export(graph)
        output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
        shutil.copyfile(graph, output / graph.name)
        (output / "replacement-edge-view.sha256").write_text(f"{hashlib.sha256(graph.read_bytes()).hexdigest()}  {graph.name}\n")
