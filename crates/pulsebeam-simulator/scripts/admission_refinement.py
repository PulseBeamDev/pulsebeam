"""Project a real, scoped controller takeover onto the checked admission model."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

CASE = "tests::webrtc_runtime::provisioned::provisioned_admission_refinement_witness"
CARRIERS = {
    "rtc": "tests::webrtc_state::plain_rtc_install_witness",
    "native": "tests::native_media::native_install_witness",
}
PREFIX = "[admission-refinement] "


class TraceError(ValueError):
    pass


def require(condition, detail):
    if not condition:
        raise TraceError(detail)


def one(records, event):
    matching = [record for record in records if record["event"] == event]
    require(len(matching) == 1, f"expected one {event}, found {len(matching)}")
    return matching[0]


def install_chain(records, candidate, carrier):
    candidate_records = [e for e in records if e.get("candidate") == candidate]
    reserve, submit, install, commit = (one(candidate_records, kind) for kind in
                                        ("reserved", "submitted", "socket_install", "committed"))
    require(all(e.get("owned") is (carrier != "rtc") for e in (reserve, submit, commit)),
            "install changed ownership mode")
    require(len({(e["socket"], e["transport"]) for e in (reserve, submit, install, commit)}) == 1,
            "install changed the reserved socket or transport incarnation")
    require(reserve["project"] == commit["project"], "commit changed the reserved project")
    require(install["accepted"] is True and install["carrier"] == carrier,
            f"missing {carrier} socket installation")
    require(records.index(reserve) < records.index(submit) < records.index(install) < records.index(commit),
            "installation must follow submission and precede commit")
    return reserve, commit


def carrier_trace(witness, carrier):
    require(witness["carrier"] == carrier, "mislabeled carrier witness")
    records = witness["events"]
    joined = {e["candidate"] for e in records if e["event"] == "reserved"}
    candidates = [e["candidate"] for e in records if e["event"] == "socket_install"
                  and e["candidate"] in joined and e["carrier"] == carrier and e["accepted"] is True]
    require(len(candidates) == len(joined) == (3 if carrier == "native" else 1)
            and set(candidates) == joined, f"unexpected joined {carrier} installs")
    chains = [install_chain(records, candidate, carrier) for candidate in candidates]
    if carrier == "native":
        (_, first), (_, viewer), (second, replacement) = chains
        answers = [e for e in records if e["event"] == "publisher_bootstrap"]
        require(len(answers) == 2 and answers[0]["successor"] is False and answers[1]["successor"] is True
                and answers[0]["candidate"] == first["candidate"]
                and answers[1]["candidate"] == replacement["candidate"]
                and records.index(first) < records.index(answers[0]) < records.index(viewer)
                and records.index(replacement) < records.index(answers[1]),
                "Native installs did not match the publisher's bootstrap responses")
        require(len({e["transport"] for e in (first, viewer, replacement)}) == 3
                and first["project"] == viewer["project"] == replacement["project"],
                "Native viewer did not join on an independent transport in the same project")
        # The edge expires the failed path before the client times out. The
        # successor presents its receipt but has no live predecessor to fence.
        prior = [e for e in records if e.get("predecessor") == first["candidate"]]
        cutoffs = [e for e in prior if e["event"] == "cutoff_observed"]
        retired = one(prior, "retired")
        require(len(cutoffs) == 2 and {e["part"] for e in cutoffs} == {"Socket", "Endpoint"}
                and all(e["accepted"] is True and e["generation"] == retired["generation"]
                        and e["transport"] == first["transport"]
                        and records.index(viewer) < records.index(e) < records.index(retired) for e in cutoffs)
                and records.index(retired) < records.index(second),
                "Native replacement did not follow the failed transport's cutoff")
    return candidates


def owner_trace(witness):
    incumbent, candidate = witness["incumbent"], witness["candidate"]
    require(incumbent != candidate, "reused connection identity")
    peers = {peer["node"]: (index, peer["incarnation"]) for index, peer in enumerate(witness["peers"])}
    sockets = witness["sockets"]
    require(peers and len(peers) == len(witness["peers"]), "missing or duplicate pinned peers")
    require(sockets and len(sockets) == len(set(sockets)), "missing or duplicate socket owners")
    records = witness["events"]
    incumbent_commit = one([e for e in records if e.get("candidate") == incumbent], "committed")
    reserve, commit = install_chain(records, candidate, "libwebrtc")
    # The owner looks up the predecessor within the authenticated ticket's
    # project, participant, and room. Do not retain those user identifiers.
    require(reserve.get("predecessor") == incumbent, "reservation did not name the installed predecessor")
    require(reserve["project"] == commit["project"] == incumbent_commit["project"], "project changed")
    require(reserve["socket"] in sockets, "unknown reservation socket")
    start, end = records.index(incumbent_commit), records.index(commit)
    require(start < records.index(reserve) < end, "attempt is outside the installed predecessor's lifetime")

    actions, origins = [], []
    fresh = {}
    part_ids = {"Socket": "SocketPart", "Endpoint": "EndpointPart"}
    requested, observed, failed = set(), {}, set()
    generation, model_generation = 0, 0
    reserved = retired = False

    for index in range(start + 1, end + 1):
        event = records[index]
        if event.get("candidate") != candidate and event.get("predecessor") != incumbent:
            continue
        kind = event["event"]

        def emit(*action, sources=(index,), origin="observed"):
            actions.append(action)
            origins.append({"origin": origin, "event_indices": sources})
        if kind == "peer_view":
            require(event["peer"] in peers, "view outside the pinned domain")
            peer, incarnation = peers[event["peer"]]
            revision = event["revision"]
            require(incarnation == event["incarnation"] and type(revision) is int and revision > 0,
                    "invalid peer view identity")
            require(type(event["fresh"]) is bool, "invalid peer freshness")
            fresh[peer] = event["fresh"]
            emit("peer-view", f"Peer{peer}", "TRUE" if fresh[peer] else "FALSE", str(revision))
        elif kind == "reserved":
            require(not reserved and event == reserve and len(fresh) == len(peers) and all(fresh.values()),
                    "reservation lacks the selected offer and fresh pinned views")
            reserved = True
            emit("offer", "NewOwner", "TRUE", origin="validated-offer-bound-to-reservation")
            emit("reserve")
        elif kind in ("submitted", "socket_install"):
            # Already checked against the exact reservation and commit. They do not
            # change the model's logical owner; that happens at commit.
            continue
        elif kind in ("cutoff_requested", "cutoff_observed"):
            part = event["part"]
            stamp = event["generation"]
            require(reserved and not retired and event["predecessor"] == incumbent and part in part_ids
                    and event["transport"] == incumbent_commit["transport"],
                    "cutoff outside the reserved predecessor and configured parts")
            require(type(stamp) is int and stamp > 0, "invalid cutoff generation")
            if kind == "cutoff_requested":
                if stamp != generation:
                    require(stamp > generation, "cutoff generation went backwards")
                    if generation:
                        require(observed.keys() == part_ids.keys() and failed,
                                "retry lacks a fully answered failed generation")
                        # No standalone retry record: the failed batch and first
                        # newer request bracket the reset in this scoped attempt.
                        emit("retry-cutoff", sources=(*observed.values(), index),
                             origin="failed-batch-followed-by-new-generation")
                    generation, model_generation = stamp, model_generation + 1
                    requested, observed, failed = set(), {}, set()
                require(part not in requested, "duplicate cutoff request")
                requested.add(part)
                emit("request-cutoff", part_ids[part], str(model_generation))
            else:
                require(stamp == generation and part in requested and part not in observed,
                        "ACK did not name an outstanding cutoff")
                accepted = event["accepted"]
                require(type(accepted) is bool, "invalid ACK outcome")
                observed[part] = index
                if not accepted:
                    failed.add(part)
                emit("observe-cutoff", part_ids[part], "1", "Incumbent", str(model_generation),
                     "TRUE" if accepted else "FALSE")
        elif kind == "retired":
            require(not retired and event["predecessor"] == incumbent, "wrong or duplicate retirement")
            require(requested == part_ids.keys(), "cutoff requests not complete")
            require(observed.keys() == part_ids.keys(), "cutoff observations not complete")
            require(not failed, "retirement followed a rejected cutoff ACK")
            retired = True
            emit("retire", "Incumbent")
        elif kind == "committed":
            require(retired and event == commit, "retirement did not precede the selected commit")
            emit("commit")
        else:
            raise TraceError(f"unmapped ownership event: {kind}")
    return actions, origins


def replay(tlc, model, replay_module, witness, actions, out, name, *, deadlock=False):
    peers = [f"Peer{index}" for index in range(len(witness["peers"]))]
    parts = ["SocketPart", "EndpointPart"]
    constants = ["NewOwner", *peers, *parts]
    assignments = "\n".join(f"    {symbol} = {symbol.lower()}" for symbol in constants)
    domain = lambda symbols: "{" + ", ".join(symbol.lower() for symbol in symbols) + "}"
    sequence = ",\n    ".join("<<" + ", ".join([json.dumps(action), *args]) + ">>" for action, *args in actions)
    max_revision = max(int(action[3]) for action in actions if action[0] == "peer-view")
    max_generation = max((int(action[2]) for action in actions if action[0] == "request-cutoff"), default=1)
    with tempfile.TemporaryDirectory(prefix="pulsebeam-refinement-", dir=os.environ["TEST_TMPDIR"]) as temp:
        root = Path(temp)
        for source in [model, replay_module]:
            shutil.copyfile(source, root / source.name)
        (root / "WitnessCase.tla").write_text(f"""---- MODULE WitnessCase ----
EXTENDS AdmissionTraceReplay
CONSTANTS {', '.join(constants)}
WitnessTrace == <<
    {sequence}
>>
""" + r"""
\* Extend only the replay vocabulary for explicit negative ACKs and retry.
\* The original replay owns the other actions and cursor semantics.
OutcomeStep ==
    IF cursor > Len(Trace) THEN FALSE
    ELSE LET event == Trace[cursor] IN
         CASE event[1] = "retry-cutoff" -> RetryCutoff /\ cursor' = cursor + 1
           [] event[1] = "observe-cutoff" ->
                /\ ObservePhysicalCutoff(event[2], CutoffStamp(event[3], event[4], event[5]), event[6])
                /\ cursor' = cursor + 1
           [] OTHER -> ReplayNext
OutcomeSpec == ReplayInit /\ [][OutcomeStep]_<<vars, cursor>>
====
""")
        (root / "WitnessCase.cfg").write_text(f"""SPECIFICATION OutcomeSpec
CONSTANTS
    Peers = {domain(peers)}
    CutoffParts = {domain(parts)}
    Candidates = {{newowner}}
    Incumbent = incumbent
    None = absent
    MaxAttempts = 1
    MaxRevision = {max_revision}
    MaxGeneration = {max_generation}
    TrackWitnesses = FALSE
    AllowPriorGeneration = FALSE
    AllowPrematureCommit = FALSE
{assignments}
    Trace <- WitnessTrace
INVARIANTS TypeOK ReservationMatchesSelected CommittedWithReservation ExclusivePhysicalOwner
           ObservedCutoffMatchesAttempt ReplayIncomplete
""")
        result = subprocess.run([tlc, "-workers", "1", "-fp", "0", "WitnessCase"], cwd=root,
                                text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=45)
        (out / f"{name}.log").write_text(result.stdout)
        if deadlock:
            require(result.returncode != 0 and "Error: Deadlock reached." in result.stdout,
                    f"{name}: expected a blocked model step, got exit {result.returncode}\n{result.stdout}")
        else:
            violations = re.findall(r"^Error: Invariant (\w+) is violated\.$", result.stdout, flags=re.MULTILINE)
            require(result.returncode == 12 and violations == ["ReplayIncomplete"],
                    f"{name}: model did not reach the complete trace with safety intact\n{result.stdout}")
    print(f"{name}: {'blocked by model' if deadlock else 'replayed to completion'}")


def run_fixture(binary, case, log):
    fixture = subprocess.run([binary, "--ignored", "--exact", case, "--nocapture", "--test-threads=1"],
                             env={**os.environ, "PULSEBEAM_SIM_SEED": "1"}, text=True,
                             stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=60)
    log.write_text(fixture.stdout)
    if fixture.returncode:
        raise RuntimeError(fixture.stdout)
    payloads = [line[len(PREFIX):] for line in fixture.stdout.splitlines() if line.startswith(PREFIX)]
    require(len(payloads) == 1, f"expected one live witness from {case}\n{fixture.stdout}")
    return json.loads(payloads[0])


def retry_control(witness, origins, actions):
    # The production fixture sees success only. Derive a counterfactual input for
    # the projector: a fully answered failed batch before the live-shaped success.
    indices = [origin["event_indices"][0] for action, origin in zip(actions, origins, strict=True)
               if action[0] in ("request-cutoff", "observe-cutoff")]
    events = list(witness["events"])
    failed_batch = [dict(events[i]) for i in indices]
    failed_ack = next(event for event in failed_batch if event["event"] == "cutoff_observed")
    failed_ack["accepted"] = False
    for i in indices:
        events[i] = {**events[i], "generation": events[i]["generation"] + 1}
    return {**witness, "events": events[:indices[0]] + failed_batch + events[indices[0]:]}


def main():
    binary, tlc, model, replay_module = map(lambda arg: Path(arg).resolve(), sys.argv[1:])
    out = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    witness = run_fixture(binary, CASE, out / "fixture.log")
    (out / "owner-witness.json").write_text(json.dumps(witness, indent=2) + "\n")
    actions, origins = owner_trace(witness)
    (out / "model-trace.json").write_text(json.dumps(actions, indent=2) + "\n")
    (out / "model-trace-origins.json").write_text(json.dumps(origins, indent=2) + "\n")
    replay(tlc, model, replay_module, witness, actions, out, "observed-order")

    counterfactual = retry_control(witness, origins, actions)
    retry_actions, retry_origins = owner_trace(counterfactual)
    require(sum(action[0] == "retry-cutoff" for action in retry_actions) == 1
            and any(action[0] == "observe-cutoff" and action[4:] == ("1", "FALSE") for action in retry_actions)
            and any(action[0] == "observe-cutoff" and action[4:] == ("2", "TRUE") for action in retry_actions),
            "retry control did not preserve ACK outcomes and generation")
    (out / "retry-control.json").write_text(json.dumps({"origin": "counterfactual", "witness": counterfactual,
                                                        "trace": retry_actions, "origins": retry_origins}, indent=2) + "\n")
    replay(tlc, model, replay_module, counterfactual, retry_actions, out, "failed-ack-retry-control")

    reordered = list(actions)
    left, right = [index for index, action in enumerate(actions) if action[0] == "observe-cutoff"][:2]
    reordered[left], reordered[right] = reordered[right], reordered[left]
    reordered.insert(left + 1, reordered[left])
    replay(tlc, model, replay_module, witness, reordered, out, "independent-cutoffs-reordered-and-duplicated")

    missing = list(witness["events"])
    missing.pop(next(index for index, e in enumerate(missing)
                     if e["event"] == "cutoff_observed" and e["predecessor"] == witness["incumbent"]))
    try:
        owner_trace({**witness, "events": missing})
    except TraceError as error:
        require(str(error) == "cutoff observations not complete", str(error))
    else:
        raise TraceError("missing cutoff evidence was accepted")
    print("missing-cutoff: rejected by completeness check")

    events = witness["events"]
    for label, kind, identity, change in [
        ("missing-install", "socket_install", "candidate", None),
        ("wrong-transport", "socket_install", "candidate", {"transport": "different-incarnation"}),
        ("wrong-socket", "socket_install", "candidate", {"socket": -1}),
        ("wrong-attempt", "submitted", "candidate", {"candidate": "unrelated-attempt"}),
        ("wrong-ownership", "submitted", "candidate", {"owned": False}),
        ("wrong-generation", "cutoff_observed", "predecessor", {"generation": 0}),
        ("wrong-cutoff-part", "cutoff_observed", "predecessor", {"part": "Other"}),
        ("wrong-cutoff-transport", "cutoff_observed", "predecessor", {"transport": "other"}),
        ("rejected-ack-without-retry", "cutoff_observed", "predecessor", {"accepted": False}),
    ]:
        connection = witness["incumbent" if identity == "predecessor" else "candidate"]
        index = next(i for i, e in enumerate(events) if e["event"] == kind and e.get(identity) == connection)
        replacement = [] if change is None else [{**events[index], **change}]
        try:
            owner_trace({**witness, "events": events[:index] + replacement + events[index + 1:]})
        except TraceError:
            print(f"{label}: rejected by ownership trace check")
        else:
            raise TraceError(f"{label}: invalid ownership evidence was accepted")

    impossible = [action for action in actions if action[0] != "commit"]
    impossible.insert(impossible.index(("reserve",)) + 1, ("commit",))
    replay(tlc, model, replay_module, witness, impossible, out, "premature-commit", deadlock=True)

    for carrier, case in CARRIERS.items():
        witness = run_fixture(binary, case, out / f"{carrier}-fixture.log")
        (out / f"{carrier}-install-witness.json").write_text(json.dumps(witness, indent=2) + "\n")
        candidates = carrier_trace(witness, carrier)
        print(f"{carrier}: checked {len(candidates)} live joined install chains")
        records = witness["events"]
        for event in records:
            if event["event"] == "socket_install" and event["candidate"] in candidates:
                field, wrong = "transport", "different-incarnation"
            elif event["event"] == "publisher_bootstrap":
                field, wrong = "candidate", candidates[1]
            else:
                continue
            changed = [{**e, field: wrong} if e is event else e for e in records]
            try:
                carrier_trace({**witness, "events": changed}, carrier)
            except TraceError:
                print(f"{carrier}: wrong {event['event']} {field} rejected")
            else:
                raise TraceError(f"{carrier}: wrong {event['event']} {field} was accepted")


if __name__ == "__main__":
    main()
