"""Run the exact production witnesses for each catalog read contract."""

import argparse
from pathlib import Path
import re
import subprocess


RESPONDERS = "control::controller::catalog::responders::tests::"
WATCH = "control::controller::replacement_tests::catalog_tests::"
HIERARCHY = "cluster::hierarchy::tests::"
DECLARATIONS = "cluster::declarations::exchange::tests::"
CUT = (
    RESPONDERS + "configured_cut_requires_current_evidence_from_each_owner",
    RESPONDERS + "coverage_counts_only_fresh_distinct_expected_incarnations_and_merges_in_order",
    RESPONDERS + "finalized_empty_room_counts_for_only_its_live_scope_and_stream",
    RESPONDERS + "conflicting_visible_owners_fail_closed",
    HIERARCHY + "sibling_routes_use_the_parent_and_only_pinned_gateway_pairs",
    HIERARCHY + "enrolled_roster_has_stable_policy_but_authorizes_only_admitted_boots",
    DECLARATIONS + "scoped_interest_final_delta_and_withdraw_use_one_lane",
    WATCH + "unavailable_configured_catalog_owner_is_not_covered_by_a_gateway",
    WATCH + "sibling_catalog_requeries_through_parent_and_fails_over_gateways",
    WATCH + "watch_reconciles_delayed_scoped_readiness_and_expired_coverage",
)
CURSOR = (
    "control::controller::catalog::tests::continuations_are_scoped_expiring_and_bounded_without_granting_authority",
    RESPONDERS + "coverage_counts_only_fresh_distinct_expected_incarnations_and_merges_in_order",
    WATCH + "regional_get_merges_filtered_native_pages_and_fences_a_replaced_lease",
    WATCH + "live_catalog_uses_bounded_ordered_presence_pages_and_independent_watches",
)


def exact_test(owner, name, *, env=None):
    result = subprocess.run(
        [owner, "--exact", name, "--test-threads=1"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=20,
        env=env,
    )
    print(result.stdout, end="", flush=True)
    if result.returncode or not re.search(
        r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
    ):
        raise SystemExit(f"{name}: expected exactly one passing owner witness")
    return result.stdout


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=("cut", "cursor"))
    parser.add_argument("owner", type=lambda path: Path(path).absolute())
    args = parser.parse_args()
    for name in CUT if args.suite == "cut" else CURSOR:
        exact_test(args.owner, name)


if __name__ == "__main__":
    main()
