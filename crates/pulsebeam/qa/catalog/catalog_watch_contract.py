"""Replay the qualified missed-wake trace at the server and native agent owners."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import tempfile
from time import monotonic

from admission_model_contract import TLC_VERSION
from catalog_owner_contract import WATCH, exact_test
from catalog_watch_recovery_contract import action_alphabet, export_trace, recovery_witness
from proof_receipt import proof_identity, require, write_receipt


SERVER_REPLAY = WATCH + "empty_catalog_recovers_a_lost_first_publisher_wake"
SERVER_CONTROLS = (
    WATCH + "catalog_query_capacity_refuses_only_excess_work",
    WATCH + "native::native_catalog_retries_and_paginates_one_coherent_cut",
)
AGENT_REPLAY = "agent::subscription::tests::closing_live_catalog_preserves_independently_owned_subscription"
AGENT_CONTROLS = (
    "resource_control::tests::catalog_continuation_retries_one_page_and_commits_only_the_exact_cut",
    "resource_control::tests::catalog_scope_change_revocation_and_server_denial_clear_visibility",
)
WIRE = ("open.frame", "initial_page_2.frame", "query_page_2.frame")


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def replay(output, server, agent, trace):
    with tempfile.TemporaryDirectory() as directory:
        work = Path(directory)
        (work / "schedule.txt").write_text("".join(f"{label}\n" for label, _ in trace))
        env = dict(os.environ, PULSEBEAM_CATALOG_REPLAY_DIR=directory)
        logs = [exact_test(agent, AGENT_REPLAY, env=env), exact_test(server, SERVER_REPLAY, env=env),
                exact_test(agent, AGENT_REPLAY, env=env)]
        server_cut = (work / "server-cut.txt").read_text()
        require((work / "client-cut.txt").read_text() == server_cut, "agent did not commit the current server cut")
        initial, current, publication = server_cut.splitlines()
        require(0 < int(initial) < int(current) and publication, "missing current publication or revision advance")
        for name in WIRE:
            (output / name).write_bytes((work / name).read_bytes())

    logs += [exact_test(server, name) for name in SERVER_CONTROLS]
    logs += [exact_test(agent, name) for name in AGENT_CONTROLS]
    (output / "watch-owners.log").write_text("\n".join(logs))
    schedule = output / "catalog_watch_replay.json"
    schedule.write_text(json.dumps({
        "schema": 1,
        "schedule": export_trace(trace),
        "projection": {
            "initial_revision": int(initial),
            "current_revision": int(current),
            "publication_id": publication,
            "wire": {name: sha256(output / name) for name in WIRE},
        },
        "owners": [SERVER_REPLAY, AGENT_REPLAY, *SERVER_CONTROLS, *AGENT_CONTROLS],
    }, indent=2, sort_keys=True) + "\n")
    return schedule


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("tlc", "model", "server", "agent"):
        parser.add_argument(arg, type=lambda path: Path(path).resolve())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    start = monotonic()
    trace = recovery_witness(args.tlc, args.model, output, action_alphabet(args.model))
    schedule = replay(output, args.server, args.agent, trace)
    identity = proof_identity(
        owner="//crates/pulsebeam:catalog_watch_contract", engine="tlc-witness+rust-owner-replay",
        sources={path.name: sha256(path) for path in (args.model, schedule, Path(__file__),
                                                      output / "missed-wake-recovery.cfg")} | {
            "server-unit-tests": sha256(args.server), "agent-core-unit-tests": sha256(args.agent),
        },
        features=("shared-catalog-datagrams", "paused-controller-clock"),
        tools={"tlc": TLC_VERSION, "runner": "Rust libtest exact witnesses"},
        properties=("MissedWakeCurrentPublication", "CoherentRevision", "ClosePreservesReceiver",
                    "ExcessQueryRefused", "ExactCutAndWrongGenerationFence", "RevokedWatchFence"),
    )
    write_receipt(output, identity,
                  domain="One complete scoped cut and the first publication on the production native catalog path",
                  trust=("The acceptance model establishes two-owner coverage separately.",
                         "The two model pages project to staging and committing one small production cut.",
                         "The host event boundary does not exercise network retries or regional transport."),
                  cost={"schedule_actions": len(trace), "owner_invocations": 3 + len(SERVER_CONTROLS) + len(AGENT_CONTROLS),
                        "elapsed_ms": int((monotonic() - start) * 1000)})


if __name__ == "__main__":
    main()
