"""Project a real, scoped controller takeover onto the checked admission model."""

import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

CASE = "tests::native_runtime::provisioned::provisioned_admission_refinement_witness"
CARRIERS = {
    "rtc": "tests::native_state::plain_rtc_install_witness",
    "quic": "tests::quic_data::quic_install_witness",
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
                                        ("reserved", "submitted", "shard_install", "committed"))
    sequence = reserve.get("sequence")
    require(sequence == submit.get("sequence") == commit.get("sequence")
            and (sequence is None if carrier == "rtc" else type(sequence) is int and sequence > 0),
            "install changed the selected attempt")
    require(len({(e["shard"], e["transport"]) for e in (reserve, submit, install, commit)}) == 1,
            "install changed the reserved shard or transport incarnation")
    require(reserve["slot"] == commit["slot"] >= 0 and reserve["project"] == commit["project"],
            "commit did not consume the selected reservation")
    require(install["accepted"] is True and install["carrier"] == carrier,
            f"missing {carrier} shard installation")
    if carrier == "quic":
        serial = submit.get("association")
        require(type(serial) is int and serial > 0 and serial == install.get("association"),
                "installation changed the selected QUIC association")
    require(records.index(reserve) < records.index(submit) < records.index(install) < records.index(commit),
            "installation must follow submission and precede commit")
    return reserve, commit


def carrier_trace(witness, carrier):
    require(witness["carrier"] == carrier, "mislabeled carrier witness")
    records = witness["events"]
    joined = {e["candidate"] for e in records if e["event"] == "reserved"}
    candidates = [e["candidate"] for e in records if e["event"] == "shard_install"
                  and e["candidate"] in joined and e["carrier"] == carrier and e["accepted"] is True]
    require(len(set(candidates)) >= (2 if carrier == "quic" else 1), f"missing joined {carrier} install")
    for candidate in candidates:
        install_chain(records, candidate, carrier)
    return candidates


def owner_trace(witness):
    incumbent, candidate = witness["incumbent"], witness["candidate"]
    require(incumbent != candidate, "reused connection identity")
    peers = {peer["node"]: (index, peer["incarnation"]) for index, peer in enumerate(witness["peers"])}
    shards = witness["shards"]
    require(peers and len(peers) == len(witness["peers"]), "missing or duplicate pinned peers")
    require(len(shards) >= 2 and len(shards) == len(set(shards)), "missing independent cutoff shards")
    records = witness["events"]
    incumbent_commit = one([e for e in records if e.get("candidate") == incumbent], "committed")
    reserve, commit = install_chain(records, candidate, "native-rtc")
    # The owner looks up the predecessor within the authenticated ticket's
    # project, participant, and room. Do not retain those user identifiers.
    require(reserve.get("predecessor") == incumbent, "reservation did not name the installed predecessor")
    require(reserve["project"] == commit["project"] == incumbent_commit["project"], "project changed")
    require(reserve["shard"] in shards, "unknown reservation shard")
    start, end = records.index(incumbent_commit), records.index(commit)
    require(start < records.index(reserve) < end, "attempt is outside the installed predecessor's lifetime")

    scoped = [e for e in records[start + 1:end + 1]
              if e.get("candidate") == candidate or e.get("predecessor") == incumbent]
    retired = one(scoped, "retired")
    requests = [e for e in scoped if e["event"] == "cutoff_requested"]
    observed = [e for e in scoped if e["event"] == "cutoff_observed"]
    require(sorted(e["shard"] for e in requests) == sorted(shards), "cutoff requests not complete")
    require(sorted(e["shard"] for e in observed) == sorted(shards), "cutoff observations not complete")
    generation = requests[0]["generation"]
    require(type(generation) is int and generation > 0
            and all(e["generation"] == generation for e in [*requests, *observed]), "cutoff generation changed")
    require(all(e["accepted"] is True for e in observed), "cutoff observation was not acknowledged")
    require(max(scoped.index(e) for e in observed) < scoped.index(retired) < scoped.index(commit), "retirement not between cutoff and commit")

    actions = []
    fresh = {}
    for event in scoped:
        kind = event["event"]
        if kind == "peer_view":
            require(event["peer"] in peers, "view outside the pinned domain")
            peer, incarnation = peers[event["peer"]]
            revision = event["revision"]
            require(incarnation == event["incarnation"] and type(revision) is int and revision > 0,
                    "invalid peer view identity")
            fresh[peer] = event["fresh"]
            actions.append(("peer-view", f"Peer{peer}", "TRUE" if fresh[peer] else "FALSE", str(revision)))
        elif kind == "reserved":
            require(len(fresh) == len(peers) and all(fresh.values()), "reservation lacks fresh pinned views")
            # Emitted only after the validated offer is bound to the reserved slot.
            actions.extend([("offer", "NewOwner", "TRUE"), ("reserve",)])
        elif kind in ("submitted", "shard_install"):
            # Already checked against the exact reservation and commit. They do not
            # change the model's logical owner; that happens at commit.
            continue
        elif kind == "cutoff_requested":
            # The scoped live witness has one selected attempt and one issued batch.
            actions.append(("request-cutoff", f"Shard{shards.index(event['shard'])}", "1"))
        elif kind == "cutoff_observed":
            actions.append(("observe-cutoff", f"Shard{shards.index(event['shard'])}", "1", "Incumbent", "1"))
        elif kind == "retired":
            actions.append(("retire", "Incumbent"))
        elif kind == "committed":
            actions.append(("commit",))
        else:
            raise TraceError(f"unmapped ownership event: {kind}")
    return actions


def replay(tlc, model, replay_module, witness, actions, out, name, *, deadlock=False):
    peers = [f"Peer{index}" for index in range(len(witness["peers"]))]
    shards = [f"Shard{index}" for index in range(len(witness["shards"]))]
    constants = ["NewOwner", *peers, *shards]
    assignments = "\n".join(f"    {symbol} = {symbol.lower()}" for symbol in constants)
    domain = lambda symbols: "{" + ", ".join(symbol.lower() for symbol in symbols) + "}"
    sequence = ",\n    ".join("<<" + ", ".join([json.dumps(action), *args]) + ">>" for action, *args in actions)
    max_revision = max(int(action[3]) for action in actions if action[0] == "peer-view")
    with tempfile.TemporaryDirectory(prefix="pulsebeam-refinement-") as temp:
        root = Path(temp)
        for source in [model, replay_module]:
            shutil.copyfile(source, root / source.name)
        (root / "WitnessCase.tla").write_text(f"""---- MODULE WitnessCase ----
EXTENDS AdmissionTraceReplay
CONSTANTS {', '.join(constants)}
WitnessTrace == <<
    {sequence}
>>
====
""")
        (root / "WitnessCase.cfg").write_text(f"""SPECIFICATION ReplaySpec
CONSTANTS
    Peers = {domain(peers)}
    CutoffShards = {domain(shards)}
    Candidates = {{newowner}}
    Incumbent = incumbent
    None = absent
    MaxAttempts = 1
    MaxRevision = {max_revision}
    MaxGeneration = 1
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


def main():
    binary, tlc, model, replay_module = map(lambda arg: Path(arg).resolve(), sys.argv[1:])
    out = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    witness = run_fixture(binary, CASE, out / "fixture.log")
    (out / "owner-witness.json").write_text(json.dumps(witness, indent=2) + "\n")
    actions = owner_trace(witness)
    (out / "model-trace.json").write_text(json.dumps(actions, indent=2) + "\n")
    replay(tlc, model, replay_module, witness, actions, out, "observed-order")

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
        ("missing-install", "shard_install", "candidate", None),
        ("wrong-transport", "shard_install", "candidate", {"transport": "different-incarnation"}),
        ("wrong-shard", "shard_install", "candidate", {"shard": -1}),
        ("wrong-attempt", "submitted", "candidate", {"sequence": 0}),
        ("wrong-generation", "cutoff_observed", "predecessor", {"generation": 0}),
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
        candidate = candidates[0]
        records = witness["events"]
        index = next(i for i, e in enumerate(records)
                     if e["event"] == "shard_install" and e["candidate"] == candidate)
        field, wrong = ("association", 0) if carrier == "quic" else ("transport", "different-incarnation")
        changed = {**records[index], field: wrong}
        try:
            carrier_trace({**witness, "events": records[:index] + [changed] + records[index + 1:]}, carrier)
        except TraceError:
            print(f"{carrier}: wrong {field} rejected")
        else:
            raise TraceError(f"{carrier}: wrong {field} was accepted")


if __name__ == "__main__":
    main()
