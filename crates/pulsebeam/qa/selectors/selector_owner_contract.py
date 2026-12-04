"""Check the finite scan model and run exact production-owner witnesses."""

import argparse
from pathlib import Path
import re
import subprocess

from selector_scan_model import explore


WITNESSES = {
    "server": (
        "control::permissions::tests::selector_wire_components_parse_as_typed_literals_or_any",
        "control::permissions::tests::wildcard_selector_does_not_widen_room_grants_or_project_authority",
        "control::topology::tests::named_source_scan_is_bounded_deduplicated_and_project_local",
        "control::topology::tests::exact_logical_source_lookup_uses_metadata_labels_for_every_kind",
        "control::topology::tests::withdrawal_reports_only_the_connection_membership_across_scopes",
        "control::lifecycle::tests::selector_scan_resolves_quiet_sources_in_granted_rooms_but_never_self",
        "control::native::session::tests::selector_scan_publishes_only_finished_sets_and_retains_bounded_membership_on_overflow",
        "control::native::session::tests::selector_declarations_are_bounded_and_retire_without_media_work",
    ),
    "core": (
        "auth::grants_tests::selector_admission_and_resolved_subscribe_are_separate",
    ),
    "proto": (
        "state::codec::tests::selector_slices_bound_geometry_and_validate_membership",
    ),
    "agent": (
        "agent::selectors::tests::exact_and_collection_video_share_the_established_slot_in_both_release_orders",
        "agent::selectors::tests::selector_desire_replays_in_a_new_connection_and_can_be_closed_offline",
        "agent::native::source_failure::tests::data_set_dispatch_checks_each_owner_and_stops_at_withdrawn_membership",
        "agent::subscription::tests::unresolved_and_denied_selector_never_inherits_another_receiver",
        "agent::subscription::tests::closing_live_catalog_preserves_independently_owned_subscription",
        "catalog::tests::agent_emits_raw_open_observes_partial_page_and_closes_without_receive_demand",
    ),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for owner in WITNESSES:
        parser.add_argument(owner, type=lambda path: Path(path).absolute())
    owners = vars(parser.parse_args())
    explore()
    for owner, names in WITNESSES.items():
        for name in names:
            result = subprocess.run(
                [owners[owner], "--exact", name, "--test-threads=1"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                timeout=20,
            )
            print(f"[{owner}] {name}\n{result.stdout}", end="", flush=True)
            if result.returncode or not re.search(
                r"^test result: ok\. 1 passed; 0 failed; 0 ignored;", result.stdout, re.M
            ):
                raise SystemExit(f"{name}: expected exactly one passing owner witness")


if __name__ == "__main__":
    main()
