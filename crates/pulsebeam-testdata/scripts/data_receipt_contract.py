"""Compare actual mixed-carrier DATA_V1 receipts with the reviewed reference."""

import argparse
from copy import deepcopy
import json
import os
from pathlib import Path
import subprocess

from data_receipts import inspect_data_receipts


def compare(actual, reference):
    inspect_data_receipts(actual)
    if actual != reference:
        raise ValueError("live mixed-carrier DATA_V1 receipts differ from the reference")


def changed_observation(actual, delivery, field, changed):
    altered = deepcopy(actual)
    case = next(case for case in altered["cases"] if case["delivery"] == delivery)
    case[field] = changed
    return altered


def require_refusal(altered, reference, expected_error):
    try:
        compare(altered, reference)
    except ValueError as error:
        if str(error) == expected_error:
            return
        raise
    raise AssertionError(f"DATA_V1 negative control did not produce: {expected_error}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for argument in ("author", "runner", "sim-binary", "incident-cli", "reference"):
        parser.add_argument(f"--{argument}", required=True, type=Path)
    args = parser.parse_args()
    receipt = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]).resolve() / "data-receipts.json"
    subprocess.run([args.author, "--runner", args.runner,
                    "--sim-binary", args.sim_binary, "--incident-cli", args.incident_cli,
                    "--out", receipt], check=True, timeout=150)

    actual = json.loads(receipt.read_text())
    reference = json.loads(args.reference.read_text())
    compare(actual, reference)
    require_refusal(changed_observation(actual, "Latest", "quic_to_sctp", list(b"SCTP to QUIC")),
                    reference, "DATA_V1 peer payload differs")
    require_refusal(changed_observation(actual, "Reliable", "subscriber_loss", {"unit_seq": 0, "repaired": False}),
                    reference, "DATA_V1 loss observations differ from the mixed-carrier fault cases")
    require_refusal(actual | {"cases": actual["cases"][::-1]}, reference,
                    "live mixed-carrier DATA_V1 receipts differ from the reference")
    print("Matched live DATA_V1 receipts and rejected altered payload, recovery and receipt order")


if __name__ == "__main__":
    main()
