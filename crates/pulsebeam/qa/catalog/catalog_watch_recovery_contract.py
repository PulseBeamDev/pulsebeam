"""Qualify TLC's catalog watch proof and retain its refinement input."""

import argparse
import ast
from dataclasses import replace
import json
import os
from pathlib import Path
import re

from admission_model_contract import Check, TRACE_STATE, TRACE_STUTTER, parse, publish, require, run


OWNER = "catalog_watch_recovery_model"
SAFETY = ("TypeOK", "CoherentCompleteLive", "LiveHasCurrentPermission", "StaleRevisionCannotReplace")
PROPERTY = "EventualVisibility"
ASSUMPTIONS = (
    "One watch, two expected owners, two pages per cut, one publication and no second add or withdrawal.",
    "A complete cut accounts for both expected owners with fresh positive or finalized empty evidence.",
    "Catalog cut revision describes a snapshot, not the latest server state; scope generation fences invalidations.",
    "At most three invalidations after the initial read; overflow, disconnect, loss of coverage and revocation clear Live and staging.",
    "Recovery requires continuing current permission and complete coverage; reconnect/restoration supplies a fresh read.",
    "Initial completion, handling a surviving wake, periodic requery and both query pages are weakly fair when enabled.",
    "A continuously serviceable read obtains coherent pages; stray candidates do not starve that service.",
    "Application wake loss/coalescence, not transport-byte reordering; no receiver, timing, or production refinement claim.",
)
FIELD = re.compile(r"^/\\ (\w+) =\s*(.*?)\s*(?=^/\\ \w+ =|\Z)", re.M | re.S)
FIELDS = {"generation", "availability", "revision", "wake", "request", "first", "live", "lastAction"}
LOSSES = {"lose_wake", "coalesce_wake"}


def tla_tuple(value):
    return ast.literal_eval(value.replace("<<", "(").replace(">>", ")"))


def page(parts):
    generation, revision, index, owners, rows = parts
    return {
        "generation": generation, "revision": revision, "index": index,
        "owners": sorted(owners), "rows": sorted(rows),
    }


def trace(observed, alphabet):
    events, _ = parse(observed.log)
    states = []
    for event in events:
        if event.code != TRACE_STATE:
            continue
        require(event.severity == 4 and event.payload.startswith(f"{len(states) + 1}: "),
                "expected consecutive TLC trace states")
        fields = FIELD.findall(event.payload)
        state = dict(fields)
        require(len(fields) == len(FIELDS) and state.keys() == FIELDS, "unexpected watch trace state")
        label = json.loads(state.pop("lastAction"))
        require(label in alphabet, f"unknown watch transition in TLC witness: {label}")
        first = tla_tuple(state.pop("first"))
        live = tla_tuple(state.pop("live"))
        states.append((label, {
            **{key: json.loads(value) for key, value in state.items()},
            "first": page(first) if first else None,
            "live": [page(part) for part in live],
        }))
    require(states and states[0][0] == "init", "missing initial state in watch trace")
    return states


def live_pair(state, revision):
    owners = {"local", "remote"}
    rows = {"publisher"} if revision == 2 else set()
    return state["live"] == [page((1, revision, 1, owners, set())), page((1, revision, 2, owners, rows))]


def missed_boundary(states):
    labels = [label for label, _ in states]
    initial = ("initial_page_1", "publish_first", "initial_page_2")
    require(all(labels.count(label) == 1 for label in initial), "missing unique initial page/publication boundary")
    first, added, last = (labels.index(label) for label in initial)
    staged = page((1, 1, 1, {"local", "remote"}, set()))
    require(first < added < last and states[first][1]["revision"] == 1
            and states[added][1]["revision"] == 2
            and all(state["first"] == staged and not state["live"] for _, state in states[first:last])
            and live_pair(states[last][1], 1), "initial read did not complete an empty cut across the first add")
    loss = [index for index, label in enumerate(labels) if label in LOSSES]
    require(len(loss) == 1 and loss[0] > added and "deliver_wake" not in labels,
            "trace did not lose or coalesce the only add wake without servicing it")
    return last, loss[0]


def qualify_control(states, recurring_count):
    missed = max(missed_boundary(states))
    cycle = len(states) - recurring_count
    require(0 <= missed <= cycle < len(states), "temporal cycle does not follow the missed wake boundary")
    require(all(label != "periodic_requery" for label, _ in states), "disabled requery ran in control")
    require(all(state["generation"] == 1 and state["revision"] == 2
                and state["availability"] == "covered" and state["request"] == "none"
                and state["first"] is None and state["wake"] in {"lost", "coalesced"}
                and live_pair(state, 1) for _, state in states[cycle:]),
            "control cycle was not stably covered and idle with an invisible first publisher")
    return cycle


def qualify_recovery(states):
    initial_done, loss = missed_boundary(states)
    labels = [label for label, _ in states[initial_done + 1:] if label not in LOSSES]
    require(labels == ["periodic_requery", "query_page_1", "query_page_2"] and loss < len(states) - 1,
            "witness did not use periodic requery to complete the missed-add recovery")
    require(all(live_pair(state, 1) for _, state in states[initial_done:-1]) and live_pair(states[-1][1], 2),
            "publisher became visible before the replacement was complete, or was missing from that replacement")


def export_trace(states):
    return [{"action": label, "state": state} for label, state in states]


def action_alphabet(model):
    labels = re.findall(r'\bLabel\("([a-z0-9_]+)"\)', model.read_text())
    alphabet = ["init", *sorted(labels)]
    require(labels and len(set(alphabet)) == len(alphabet), "missing or non-unique watch action labels")
    return alphabet


def safety_check(model):
    return Check("watch-safety", model.stem, SAFETY, check_deadlock=False,
                 constants="CONSTANTS\n    RequeryEnabled = TRUE\n")


def recovery_witness(tlc, model, output, alphabet):
    witness, _, _ = run(tlc, model, output, replace(
        safety_check(model), name="missed-wake-recovery", invariants=(*SAFETY, "NoMissedWakeRecovery"),
        violation="NoMissedWakeRecovery",
    ))
    recovered = trace(witness, alphabet)
    qualify_recovery(recovered)
    return recovered


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tlc", type=lambda path: Path(path).resolve())
    parser.add_argument("model", type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    alphabet = action_alphabet(args.model)

    safety = safety_check(args.model)
    run(args.tlc, args.model, output, safety)
    fair = replace(safety, name="watch-fair", specification="FairSpec", property=PROPERTY)
    result = run(args.tlc, args.model, output, fair)
    recovered = recovery_witness(args.tlc, args.model, output, alphabet)

    disabled, control, _ = run(args.tlc, args.model, output, replace(
        fair, name="no-periodic-requery", constants="CONSTANTS\n    RequeryEnabled = FALSE\n",
        temporal_violation=True,
    ))
    missed = trace(disabled, alphabet)
    cycle = qualify_control(missed, len(control["recurring_states"]))
    events, _ = parse(disabled.log)
    closing = [event for event in events if event.severity == 4][-1]

    (output / "catalog_watch_recovery.json").write_text(json.dumps({
        "schema": 1,
        "alphabet": alphabet,
        "assumptions": ASSUMPTIONS,
        "premise": "The first publisher appears between initial pages; its wake is lost or coalesced.",
        "property": PROPERTY,
        "recovery": export_trace(recovered),
        "no_periodic_requery": {
            "cycle_start": cycle,
            "closure": "stutter" if closing.code == TRACE_STUTTER else "back_edge",
            "trace": export_trace(missed),
        },
    }, indent=2, sort_keys=True) + "\n")
    publish(output, OWNER, fair, result, assumptions=ASSUMPTIONS)
    print("Qualified missed-add recovery and no-periodic-requery temporal counterexample")


if __name__ == "__main__":
    main()
