"""Run the existing delayed endpoint ACK witness against the production controller."""

import os
from pathlib import Path
import sys

from regional_boot_contract import exact_test


if __name__ == "__main__":
    log = exact_test(
        Path(sys.argv[1]).absolute(),
        "control::controller::replacement_tests::"
        "native_delete_waits_for_late_materialization_and_applied_cleanup",
    )
    (Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"]) / "delayed-owner-ack.log").write_text(log)
