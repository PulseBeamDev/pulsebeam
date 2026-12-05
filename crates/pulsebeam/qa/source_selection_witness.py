"""Require existing owner witnesses at the named-source decision boundaries."""

from pathlib import Path
import re
import subprocess
import sys


CASES = {
    "control::lifecycle::tests": (
        "indexed_exact_source_lookup_fences_self_stale_and_ambiguous_publications",
        "overlapping_subscriptions_do_not_duplicate_candidate_or_binding_state",
    ),
    "control::native::session::tests": (
        "missing_source_preparation_deadlines_expire_cancel_or_resolve_without_ending_the_source",
        "logical_subscription_resolves_without_discover_and_tracks_replacement",
        "logical_subscription_keeps_one_reservation_across_scoped_receiver_replacement",
        "fabric_receiver_offers_are_versioned_and_rotate_with_the_authenticated_source",
        "execution_attempts_and_grants_fence_stale_work_and_expired_commits",
    ),
    "fabric_node::core::fabric_tests": (
        "exact_receiver_membership_and_endpoint_incarnations_fence_local_handoff",
        "shard_data_notice_admits_only_current_exact_receivers",
    ),
    "participant::downstream::video::assignment_tests": (
        "force_switch_to_different_track_clears_active_immediately",
    ),
}


def main():
    binary = Path(sys.argv[1]).absolute()
    for module, cases in CASES.items():
        for case in cases:
            name = f"{module}::{case}"
            result = subprocess.run([binary, "--exact", name], capture_output=True,
                                    text=True, timeout=15, check=False)
            print(result.stdout, result.stderr, sep="", end="", flush=True)
            if result.returncode or not re.search(
                r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
            ):
                raise SystemExit(f"expected exactly one passing owner test: {name}")


if __name__ == "__main__":
    main()
