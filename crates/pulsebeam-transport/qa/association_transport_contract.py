"""Check typed transport transitions and their real engine boundary witnesses."""

import json
import os
from pathlib import Path
import re
import subprocess
import sys


CASES = {
    "association_transport_transitions": (
        "typed_epoch_prefixes_and_drain_partitions",
        "refused_srtp_install_does_not_publish_connected",
        "event_backpressure_retires_unread_dtls_outputs",
    ),
    "dtls::tests": (
        "automatic_dtls_prefers_13_aes_256_gcm_and_aead_srtp",
        "automatic_dtls_falls_back_to_12_within_the_handshake",
    ),
    "tests": (
        "pending_dtls_retention_is_byte_bounded_before_path_selection",
        "wrong_tuple_and_bad_fingerprint_never_reach_media",
        "close_drains_dtls_alert_without_a_timer",
    ),
}


def main():
    binary = Path(sys.argv[1]).absolute()
    logs = []
    passed = []
    for module, cases in CASES.items():
        for case in cases:
            name = f"dtls_srtp::{module}::{case}"
            result = subprocess.run(
                [binary, "--exact", name, "--nocapture"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=20,
                check=False,
            )
            print(result.stdout, end="", flush=True)
            if result.returncode or not re.search(
                r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
            ):
                raise SystemExit(f"expected exactly one passing Rust test: {name}")
            logs.append(result.stdout)
            passed.append(name)
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    (output / "transport-transitions.log").write_text("".join(logs), encoding="utf-8")
    (output / "transport-transitions.json").write_text(
        json.dumps({"schema": 1, "passed": passed}, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
