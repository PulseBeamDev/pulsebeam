"""Check socket installation and exact connection identity on all three carriers."""

import json
import os
from pathlib import Path
import subprocess
import sys

CARRIERS = {
    "libwebrtc": "tests::webrtc_runtime::provisioned::provisioned_admission_refinement_witness",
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
    expected = {"native": 3, "libwebrtc": 2, "rtc": 1}
    require(len(candidates) == len(joined) == expected[carrier]
            and set(candidates) == joined, f"unexpected joined {carrier} installs")
    chains = [install_chain(records, candidate, carrier) for candidate in candidates]
    if carrier == "libwebrtc":
        require(candidates == witness["connections"], "installed connections differ from session responses")
        require(len({commit["transport"] for _, commit in chains}) == 2,
                "independent sessions reused a transport")
    if carrier == "native":
        (_, first), (_, viewer), (second, replacement) = chains
        answers = [e for e in records if e["event"] == "publisher_bootstrap"]
        require(len(answers) == 2
                and answers[0]["candidate"] == first["candidate"]
                and answers[1]["candidate"] == replacement["candidate"]
                and records.index(first) < records.index(answers[0]) < records.index(viewer)
                and records.index(replacement) < records.index(answers[1]),
                "Native installs did not match the publisher's bootstrap responses")
        require(len({e["transport"] for e in (first, viewer, replacement)}) == 3
                and first["project"] == viewer["project"] == replacement["project"],
                "Native viewer did not join on an independent transport in the same project")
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
    binary = Path(sys.argv[1]).resolve()
    out = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])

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
