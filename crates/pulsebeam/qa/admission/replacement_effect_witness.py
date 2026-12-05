"""Run exact delayed-owner and physical writer retirement witnesses."""

import os
from pathlib import Path
import sys

from regional_boot_contract import exact_test


if __name__ == "__main__":
    owner = Path(sys.argv[1]).absolute()
    artifacts = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])
    for name, case in (
        ("delayed-owner-ack", "native_delete_waits_for_late_materialization_and_applied_cleanup"),
        ("cross-residence-writer", "cross_residence::cross_residence_rejoin_waits_for_last_original_writer"),
    ):
        log = exact_test(owner, f"control::controller::replacement_tests::{case}")
        (artifacts / f"{name}.log").write_text(log)
