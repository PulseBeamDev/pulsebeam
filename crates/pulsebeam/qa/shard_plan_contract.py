"""Run the exact compiled-plan owner witnesses; a missing case fails the gate."""

from pathlib import Path
import re
import subprocess
import sys


WITNESSES = (
    "control::topology::tests::a_retired_destination_gets_a_fresh_track_route",
    "route::tests::accounting_is_scoped_to_one_incarnation",
    "shard_update::tests::lifecycle_and_plan_are_one_ordered_generation_without_shared_interpretation",
    "shard_update::tests::queued_generations_remain_in_order",
    "shard::core::wrong_owner_tests::route_retirement_waits_for_the_bounded_plan_cursor",
    "shard::core::wrong_owner_tests::replacement_waits_for_old_plans_to_release_the_participant_handle",
    "shard::core::wrong_owner_tests::compiled_network_reverse_overrides_the_local_reverse_route",
    "shard::core::fabric_tests::exact_installed_plan_and_endpoint_incarnations_fence_local_candidate_handoff",
    "shard::core::fabric_tests::shard_mailbox_preserves_fabric_image_and_fences_rebound_sources",
    "shard::core::fabric_tests::wan_child_receipt_requires_the_installed_plan_and_exact_window",
    "control::link::tests::late_installation_ack_cannot_resurrect_a_retired_destination",
    "control::link::tests::route_binding_retires_only_after_destination_cutoff_and_fences_queued_work",
    "control::link::simulation::udp_host_fanout_saturation_and_cutoffs_preserve_delivery_boundaries",
)


def main():
    owner = Path(sys.argv[1]).absolute()
    result = subprocess.run(
        [owner, "--exact", *WITNESSES, "--test-threads=1"],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        timeout=30,
    )
    print(result.stdout, end="", flush=True)
    if result.returncode or not re.search(
        rf"^test result: ok\. {len(WITNESSES)} passed; 0 failed; 0 ignored;", result.stdout, re.M
    ):
        raise SystemExit("expected every compiled-plan owner witness to pass")


if __name__ == "__main__":
    main()
