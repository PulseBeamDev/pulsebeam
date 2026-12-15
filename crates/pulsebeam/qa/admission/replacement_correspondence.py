"""Compare the two complete finite replacement graphs, not counts or sample traces."""

from collections import deque
from dataclasses import dataclass, field, replace
from hashlib import file_digest, sha256
import json
import os
from pathlib import Path
import re
import sys
import tempfile

from admission_model_contract import admission_check, require, run
from proof_resources import measure, measure_self


# Names are distinct TLC model values. Numeric identities are typed by their
# positions in the state and label schemas, never inferred by graph matching.
IDENTITIES = {
    "peers": {"peerA": 0, "peerB": 1},
    "parts": {"socketPart": 0, "endpointPart": 1},
    "owners": {"incumbent": 0, "candidateA": 1, "candidateB": 2},
}
BOUNDS = {"max_attempts": 2, "max_revision": 1, "max_generation": 2}
DOMAIN = {
    "peers": list(IDENTITIES["peers"].values()),
    "parts": list(IDENTITIES["parts"].values()),
    "candidates": [IDENTITIES["owners"][c] for c in ("candidateA", "candidateB")],
    "incumbent": IDENTITIES["owners"]["incumbent"],
    **BOUNDS,
}
FIELDS = ("current", "live", "attempt", "pending", "reserved", "authority_current", "fresh",
          "revisions", "generation", "batch", "issued", "retirement", "installed", "witnessed")
TOKENS = {"<<": "[", ">>": "]", "{": "[", "}": "]", "TRUE": "true", "FALSE": "false", "absent": "null",
          **{name: json.dumps(name) for group in IDENTITIES.values() for name in group}}
TOKENS_RE = re.compile('|'.join(re.escape(t) if not t.isalpha() else rf'\b{t}\b' for t in TOKENS))
RECORD = re.compile(r'^<<"(init|edge)", (.*)>>$')


def key(value):
    # JSON keys keep booleans and numbers distinct (unlike Python tuples).
    return json.dumps(value, separators=(",", ":"), sort_keys=True)


def digest(path):
    with path.open("rb") as data:
        return file_digest(data, 'sha256').hexdigest()


def tlc_value(text):
    return json.loads(TOKENS_RE.sub(lambda m: TOKENS[m[0]], text))


def identity(role, value):
    require(value in IDENTITIES[role], f"unexpected TLC {role} identity {value!r}")
    return IDENTITIES[role][value]


def stamp_ids(stamp):
    if stamp is not None:
        stamp[1] = identity("owners", stamp[1])


def retirement_ids(proof):
    if proof is not None:
        stamp_ids(proof[0])
        proof[1] = [identity("parts", s) for s in proof[1]]


def tlc_state_ids(state):
    state["current"] = identity("owners", state["current"])
    state["live"] = [identity("owners", o) for o in state["live"]]
    state["fresh"] = [identity("peers", p) for p in state["fresh"]]
    if (pending := state["pending"]) is not None:
        pending[:2] = [identity("owners", o) for o in pending[:2]]
    if (reserved := state["reserved"]) is not None:
        reserved[0] = identity("owners", reserved[0])
    if (batch := state["batch"]) is not None:
        stamp_ids(batch[0])
        for i in (1, 3):  # requested, failed
            batch[i] = [identity("parts", s) for s in batch[i]]
        for stamp in batch[2]:  # each observed stamp, not just its part
            stamp_ids(stamp)
    for issued in state["issued"]:
        issued[0] = identity("parts", issued[0])
        stamp_ids(issued[1])
    retirement_ids(state["retirement"])
    if (installed := state["installed"]) is not None:
        if installed[0] is not None:
            installed[0][0] = identity("owners", installed[0][0])
        retirement_ids(installed[1])


def tlc_label_key(raw):
    label = tlc_value(raw)
    if label[0] == "PeerView":
        label[1] = identity("peers", label[1])
    elif label[0] == "Offer":
        label[1] = identity("owners", label[1])
    elif label[0] in ("RequestCutoff", "ObserveCutoff"):
        label[1] = identity("parts", label[1])
        if label[0] == "ObserveCutoff":
            stamp_ids(label[2])
    return key(label)


def state_key(state):
    for field in ("live", "fresh", "issued"):
        state[field].sort()
    batch = state["batch"]
    if batch is not None:
        batch[1].sort()  # requested
        batch[3].sort()  # failed
    for proof in (state["retirement"], state["installed"][1] if state["installed"] else None):
        if proof is not None:
            proof[1].sort()
    state["witnessed"].sort()
    return key(state)


@dataclass
class Graph:
    initial: set = field(default_factory=set)
    successors: dict = field(default_factory=dict)
    declared_labels: int | None = None
    singletons: dict = field(default_factory=dict, repr=False)

    def add(self, pre, label, post):
        row = self.successors[pre]
        targets = row.get(label)
        if targets is None:
            # Most edges are deterministic. Share these sets across incoming
            # edges without losing the ability to detect extra same-label targets.
            if post not in self.singletons:
                self.singletons[post] = frozenset((post,))
            row[label] = self.singletons[post]
        else:
            require(post not in targets, "duplicate labelled edge in graph export")
            row[label] = targets | {post}

    def stats(self):
        rows = self.successors
        return {"init": len(self.initial), "states": len(rows),
                "enabled_labels": len({label for row in rows.values() for label in row}),
                "edges": sum(len(posts) for row in rows.values() for posts in row.values()),
                "self_loops": sum(pre in posts for pre, row in rows.items() for posts in row.values())}


def read_executable(path):
    data = json.loads(path.read_bytes())
    require(data["schema"] == "pulsebeam.replacement-edge-view/v1"
            and data["domain"] == "replacement-safety-2-1-2"
            and all(key(data[name]) == key(value) for name, value in DOMAIN.items()),
            "wrong executable graph schema or domain")
    states = []
    for state in data["states"]:
        require(state.keys() == set(FIELDS) - {"witnessed"}, "wrong executable state fields")
        state["witnessed"] = []
        if (batch := state["batch"]) is not None:
            stamp, _, observed, _, _ = batch
            require(len(set(observed)) == len(observed) and set(observed) <= set(DOMAIN["parts"]),
                    "invalid executable observation mask")
            batch[2] = [stamp if i in observed else None for i in DOMAIN["parts"]]
        states.append(state_key(state))
    labels = list(map(key, data["labels"]))
    require(len(set(states)) == len(states) and len(set(labels)) == len(labels),
            "non-injective executable state or label encoding")

    def index(items, i):
        require(type(i) is int and 0 <= i < len(items), "invalid executable graph reference")
        return items[i]

    graph = Graph({index(states, data["init"])}, {state: {} for state in states}, len(labels))
    for pre, label, post in data["edges"]:
        graph.add(index(states, pre), index(labels, label), index(states, post))
    return graph


def read_tlc(path, counts):
    graph = Graph()
    states, labels = {}, {}

    def normalize(raw):
        if raw not in states:
            values = tlc_value(raw)
            state = dict(zip(FIELDS[:-2], values[:-3], strict=True))
            reservation, proof, state["witnessed"] = values[-3:]
            state["installed"] = None if reservation is None and proof is None else [reservation, proof]
            tlc_state_ids(state)
            normalized = state_key(state)
            require(normalized not in graph.successors, "non-injective TLC state encoding")
            graph.successors[normalized] = {}
            states[raw] = normalized
        return states[raw]

    with path.open() as capture:
        for line in capture:
            record = RECORD.fullmatch(line.rstrip("\n"))
            require(record is not None, f"invalid TLC capture record: {line[:120]}")
            kind, payload = record.groups()
            if kind == "init":
                state = normalize(payload)
                require(state not in graph.initial, "duplicate TLC Init")
                graph.initial.add(state)
            else:
                # EdgeState tuples contain no strings when witnesses are disabled.
                pre, label_and_post = payload.split(', <<"', 1)
                label, post = label_and_post.split(">>, <<", 1)
                label = '<<"' + label + '>>'
                if label not in labels:
                    labels[label] = tlc_label_key(label)
                graph.add(normalize(pre), labels[label], normalize("<<" + post))
    stats = graph.stats()
    require(stats["states"] == counts["distinct"] and stats["init"] + stats["edges"] == counts["generated"],
            f"TLC capture does not cover the exhausted search: {stats} vs {counts}")
    return graph


def difference(tlc, exe):
    if tlc.initial != exe.initial:
        return {"depth": 0, "kind": "Init", "path": [],
                "tlc": list(map(json.loads, sorted(tlc.initial))), "executable": list(map(json.loads, sorted(exe.initial)))}

    parents = {state: None for state in tlc.initial}
    queue = deque(sorted(parents))
    while queue:
        pre = queue.popleft()
        left, right = tlc.successors[pre], exe.successors[pre]
        if left != right:
            label = min(label for label in left.keys() | right.keys() if left.get(label) != right.get(label))
            path = []
            pos = pre
            while parents[pos] is not None:
                prior, action = parents[pos]
                path.append({"label": json.loads(action), "post": json.loads(pos)})
                pos = prior
            return {"kind": "successors", "depth": len(path) + 1, "init": json.loads(pos),
                    "path": list(reversed(path)), "label": json.loads(label),
                    "tlc": list(map(json.loads, sorted(left.get(label, ())))),
                    "executable": list(map(json.loads, sorted(right.get(label, ()))))}
        for label, posts in sorted(left.items()):
            for post in sorted(posts):
                if post not in parents:
                    parents[post] = (pre, label)
                    queue.append(post)
    require(parents.keys() == tlc.successors.keys() == exe.successors.keys(),
            "graph export includes states not reachable from the compared Init")
    return None


def controls(tlc, exe):
    initial, = exe.initial
    peer = key(["PeerView", 0, False, 0])
    other = key(["PeerView", 1, False, 0])
    offer = key(["Offer", 1, True])
    reserve = key(["Reserve"])
    requested = key(["RequestCutoff", 0, 1])
    observed = key(["ObserveCutoff", 0, [1, 0, 1], True])
    rejected = key(["ObserveCutoff", 0, [1, 0, 1], False])
    refusal = key(["Offer", 1, False])

    def target(pre, label):
        post, = exe.successors[pre][label]
        return post

    reserved = target(target(initial, offer), reserve)
    awaiting = target(reserved, requested)
    acknowledged = target(awaiting, observed)
    init_mismatch = difference(tlc, replace(exe, initial={reserved}))
    require(init_mismatch and init_mismatch["kind"] == "Init" and init_mismatch["depth"] == 0,
            "changed Init did not produce a zero-step difference")
    findings = {"wrong-init": init_mismatch}

    def detects(name, pre, changes, expected_label, depth, *, equal_count=False):
        old = exe.successors[pre]
        new = dict(old)
        for label, posts in changes.items():
            if posts is None:
                del new[label]
            else:
                new[label] = posts
        if equal_count:
            require(sum(map(len, old.values())) == sum(map(len, new.values())), f"{name} did not preserve counts")
        mismatch = difference(tlc, replace(exe, successors={**exe.successors, pre: new}))
        require(mismatch and mismatch["depth"] == depth and key(mismatch["label"]) == expected_label,
                f"{name} did not produce its shortest difference")
        findings[name] = mismatch

    detects("missing-edge", initial, {peer: None}, peer, 1)
    extra = key(["Commit"])
    detects("extra-edge", initial, {extra: {initial}}, extra, 1)
    detects("equal-count-label-swap", initial,
            {peer: exe.successors[initial][other], other: exe.successors[initial][peer]}, peer, 1, equal_count=True)
    detects("missing-refusal-self-loop", initial, {refusal: None}, refusal, 1)
    detects("missing-duplicate-ack-self-loop", acknowledged, {observed: None}, observed, 5)
    detects("missing-rejected-ack", awaiting, {rejected: None}, rejected, 4)
    detects("wrong-ack-outcome", awaiting, {observed: exe.successors[awaiting][rejected]}, observed, 4,
            equal_count=True)
    wrong_generation = key(["RequestCutoff", 0, 2])
    detects("wrong-generation", reserved, {requested: None, wrong_generation: {awaiting}}, requested, 3, equal_count=True)
    return findings


def main():
    tlc, model, capture, executable = [Path(arg).resolve() for arg in sys.argv[1:]]
    out = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).resolve()
    check = replace(admission_check("replacement-tlc"), module=capture.stem, invariants=(),
                    specification="CaptureSpec")
    identities = ''.join(f"    {name} = {name}\n" for role in ("peers", "parts") for name in IDENTITIES[role])
    check = replace(check, constants=check.constants + identities + """\
    CaptureEdges <- CaptureEnabled
    CapturedState <- EdgeState
    CapturedLabel <- EdgeLabel
""")
    with tempfile.TemporaryDirectory(prefix="replacement-correspondence-", dir=os.environ["TEST_TMPDIR"]) as temp:
        root = Path(temp).resolve()
        edge_view = root / "replacement-edge-view.json"
        exported = measure([executable, edge_view], "rust-edge-view", cwd=root, timeout=20)
        print(exported.stdout, end="")
        print(exported.stderr, end="", file=sys.stderr)
        exported.check_returncode()
        observed, counts, elapsed_ms = run(tlc, capture, out, check, (model,), user_file=root / "tlc-edges")
        executable_graph = read_executable(edge_view)
        tla_graph = read_tlc(root / "tlc-edges", counts)
        evidence = {
            "schema": "pulsebeam.replacement-correspondence/v1",
            "identities": IDENTITIES, "bounds": BOUNDS,
            "sha256": {path.name: digest(path) for path in (tlc, model, capture, executable, edge_view)}
                      | {"Model.cfg": sha256(observed.config.encode()).hexdigest()},
            "tlc": tla_graph.stats(), "executable": executable_graph.stats(),
            "executable_label_table_entries": executable_graph.declared_labels, "tlc_ms": elapsed_ms,
            "difference": difference(tla_graph, executable_graph),
        }
        if evidence["difference"] is None:
            evidence["negative_controls"] = controls(tla_graph, executable_graph)
        (out / "replacement-correspondence.json").write_text(json.dumps(evidence, indent=2) + "\n")
        require(evidence["difference"] is None, json.dumps(evidence["difference"], indent=2))
        print(f"replacement labelled graphs agree: {evidence['tlc']}")


if __name__ == "__main__":
    with measure_self("graph-comparison"):
        main()
