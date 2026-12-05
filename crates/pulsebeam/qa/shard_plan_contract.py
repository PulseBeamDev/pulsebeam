"""Run the exact receiver and endpoint owner witnesses; a missing case fails the gate."""

from pathlib import Path
import re
import subprocess
import sys


WITNESSES = (
    "control::link::tests::link_quarantines_an_endpoint_slot_only_after_its_cutoff",
    "link::routes::tests::a_live_attempt_cannot_be_retargeted",
    "link::routes::tests::withdrawal_keeps_the_slot_until_the_barrier_and_quarantine",
    "fabric_node::fabric_owner::revision::tests::transit_and_receiver_changes_share_one_ordered_generation",
    "fabric_node::fabric_owner::revision::tests::queued_generations_remain_in_order",
    "fabric_node::core::wrong_owner_tests::route_retirement_waits_for_all_receiver_withdrawals",
    "fabric_node::core::wrong_owner_tests::replacement_waits_for_exact_receiver_withdrawal",
    "fabric_node::core::fabric_tests::local_publication_acceptance_binds_the_exact_feedback_owner",
    "fabric_node::core::wrong_owner_tests::stale_feedback_cannot_poison_the_replacement_origin",
    "fabric_node::router::tests::pending_feedback_waits_for_its_exact_origin_and_coalesces_requests",
    "fabric_node::core::fabric_tests::exact_receiver_membership_and_endpoint_incarnations_fence_local_handoff",
    "fabric_node::core::fabric_tests::shard_data_notice_admits_only_current_exact_receivers",
    "fabric_node::core::fabric_tests::wan_child_receipt_requires_membership_or_transit_and_exact_window",
    "fabric_node::core::fabric_tests::candidate_signaling_cannot_create_or_reopen_a_mirror",
    "control::fabric_workers::tests::exact_worker_receipts_activate_once_until_destination_withdrawal",
    "control::fabric_workers::tests::withdrawn_worker_lifetime_retains_its_credit_until_both_owners_drain",
    "control::controller::publication_retirement::tests::remote_residence_survives_withdrawal_until_its_exact_owner_drains",
    "control::lifecycle::tests::routed_viewer_visibility_requires_current_demand_and_never_admits_transit",
    "control::link::tests::late_installation_ack_cannot_resurrect_a_retired_destination",
    "control::link::feedback::tests::publisher_feedback_waits_for_install_and_revokes_exact_attempt",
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
        raise SystemExit("expected every receiver and endpoint owner witness to pass")


if __name__ == "__main__":
    main()
