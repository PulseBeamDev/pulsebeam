"""Qualify the finite declaration cut and authenticated association models."""

import argparse
from dataclasses import replace
import os
from pathlib import Path
import re

from admission_model_contract import Check, publish, require, run
from regional_boot_contract import exact_test


CUT = "declarations::"
EXCHANGE = "cluster::declarations::exchange::"


def witness(tlc, model, output, check, name):
    run(tlc, model, output, replace(check, name=name, property=None, specification="Spec",
                                   invariants=(*check.invariants, name), violation=name))


def check_cut(tlc, model, output, owner):
    trace = exact_test(owner, CUT + "cut_tests::cut_model_owner_trace")
    rows = [int(row) for row in re.findall(r"^CUT_ROW (\d+)$", trace, re.M)]
    require(len(rows) == len(set(rows)) == 30, "missing or duplicate cut owner rows")
    exact_test(owner, CUT + "tests::incomplete_oversized_or_out_of_scope_cuts_never_become_ready")
    exact_test(owner, CUT + "cut_tests::exact_delta_capacity_keeps_noop_but_rejects_growth")
    check = Check("cut", model.stem,
                  ("TypeOK", "ScopedBound", "FinalProvenance", "CutStep", "OwnerAgreement"),
                  constants=f"CONSTANTS\n    OwnerTrace = {{{', '.join(map(str, sorted(rows)))}}}\n",
                  check_deadlock=False)
    result = run(tlc, model, output, check)
    for name in ("NoStagingFull", "NoReadyFull"):
        witness(tlc, model, output, check, name)
    publish(output, "declaration_cut_model", check, result, assumptions=(
        "one selected interest at a time; finite representatives for project, optional room and kind",
        "capacity two and revisions one through four; Rust exercises MAX_DECLARATIONS at the real boundary",
        "observed Rust error and ready view compared at every prefix of three finite owner histories",
    ))


def final_pending(state, fresh_seconds):
    now = re.search(r"^/\\ now = (\d+)$", state, re.M)
    publisher = re.search(r"^/\\ publisher = \[([^\]]+)\]$", state, re.M)
    if not now or not publisher:
        return False
    fields = dict(re.findall(r"(\w+) \|-> (\w+)", publisher[1]))
    return (all(part in state for part in ('phase = "again"', "live |-> TRUE",
                                           "responseQ = <<>>", "recovered = FALSE"))
            and fields.get("finalNeeded") == "TRUE"
            and int(now[1]) < min(fresh_seconds, int(fields["expires"]))
            and int(fields["rev"]) < 3)  # DeclarationAssociation.MaxRev


def check_association(tlc, model, output, owner):
    probe = exact_test(owner, EXCHANGE + "association_tests::exact_refresh_expiry_and_scoped_withdraw")
    seconds = re.findall(r"^ASSOCIATION_SECONDS (\d+) (\d+)$", probe, re.M)
    require(seconds == [("2", "6")], "missing checked refresh and expiry from Rust owner")
    refresh, fresh = seconds[0]
    exact_test(owner, EXCHANGE + "association_tests::full_lane_then_disconnect_before_final_and_fresh_reconnect")
    exact_test(owner, EXCHANGE + "tests::missing_delta_resyncs_only_its_scoped_interest")
    constants = (f"CONSTANTS\n    RefreshSeconds = {refresh}\n    FreshSeconds = {fresh}\n"
                 "    DropFinalFairness = FALSE\n")
    check = Check("association", model.stem, ("TypeOK", "AssociationAgreement", "FifoOrder", "ScopedWithdraw"),
                  property="Recovery", constants=constants, check_deadlock=False, specification="FairSpec")
    result = run(tlc, model, output, check)
    for name in ("NoBlockedFinal", "NoFinalThenDelta", "NoRecovered", "NoRefresh", "NoExpiry"):
        witness(tlc, model, output, check, name)
    _, starvation, _ = run(tlc, model, output, replace(
        check, name="unfair-final", temporal_violation=True,
        constants=constants.replace("DropFinalFairness = FALSE", "DropFinalFairness = TRUE"),
    ))
    require(all(final_pending(state, int(fresh)) for state in starvation["recurring_states"]),
            "starvation control did not leave an enabled fresh Final pending after reconnect")
    publish(output, "declaration_association_model", check, result, assumptions=(
        "authenticated FIFO association and fencing are premises covered by regional_lane_contract",
        "two bounded directions, one tracked exact-room interest, two sends and three revisions per association",
        "disconnect before a queued Final, at most one reconnect, six-second logical clock horizon",
        "deadlines after the horizon share a sentinel; Rust checks the actual deadlines",
        "continuing recovery window and weak fairness of interest send, Final send and both receive actions",
        "no claim of TLS, deadline-constrained delivery, availability under repeated failures or global convergence",
    ))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tlc", type=lambda path: Path(path).resolve())
    parser.add_argument("model", type=lambda path: Path(path).resolve())
    parser.add_argument("owner", type=lambda path: Path(path).absolute())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    cases = {"DeclarationCut": check_cut, "DeclarationAssociation": check_association}
    cases[args.model.stem](args.tlc, args.model, output, args.owner)


if __name__ == "__main__":
    main()
