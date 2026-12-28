"""Run the exact production witnesses for each catalog read contract."""

import argparse
from pathlib import Path
import re
import subprocess


EDGE = "cluster::fabric::edge::tests::"
DECLARE = "cluster::fabric::declaration::tests::"
WATCH = "control::controller::replacement_tests::catalog_tests::"
CUT = (
    EDGE + "enumeration_ends_before_future_matches_and_never_discloses_denied_publications",
    EDGE + "scoped_handle_projects_all_filters_atomically_and_enumerates_overlap_once",
    EDGE + "observer_cuts_advance_only_for_visible_changes_and_close_on_release",
    EDGE + "temporary_absence_preserves_selection_and_history_and_refuses_untracked_matches",
    DECLARE + "observation_crosses_two_boundaries_and_release_drains_both_directions",
    DECLARE + "crossed_withdrawals_cannot_revive_an_inactive_supply_or_reuse_its_id",
    DECLARE + "selected_gateway_overwrites_ingress_and_never_returns_to_the_supplying_region",
    WATCH + "empty_catalog_recovers_a_lost_first_publisher_wake",
    WATCH + "catalog_query_capacity_refuses_only_excess_work",
)
CURSOR = (
    "control::controller::catalog::tests::continuations_are_scoped_to_the_exact_cut_and_expire",
    WATCH + "native::native_catalog_retries_and_paginates_one_coherent_cut",
    WATCH + "catalog_paginates_presence_independently_of_known_source_subscription",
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
