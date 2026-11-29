"""Check the finite routed observation model and exercise the shipped boundary.

Drive abstracts Discovery::time (clock::reference::Snapshot::at, bounded
uncertainty, nondecreasing wall floor) and drive's expiration sweep to one
post-drive state. Apply abstracts the later, clock- and deadline-checked handoff
of AdmittedDiscovery. A beat stands for elapsed announcement lifetime, without
reimplementing projection arithmetic, timestamp skew or monotonic deadlines.
RoutedAvailable and DirectAvailable are the one-slot views of Discovery::report
when its reporting interval is due, not a promise that gauges update on every
drive. Observe and Submit model the scoped signature observation and candidate
reservation; Persist is the successful broker / Store::discover boundary. The
Rust witnesses exercise the real adapters, journal and direct pinned lane.
"""

import argparse
from dataclasses import replace
import os
from pathlib import Path

import admission_model_contract as tlc
import regional_boot_contract as direct


MODEL = "RoutedDiscovery"
SAFETY = ("TypeOK", "Scoped", "DurablyBacked", "QualifiedAvailability")
REACH = (
    "NoFreshClockLoss", "NoQualifiedExpiry", "NoIndependentDirectLoss", "NoRequalifiedReplay",
)
ROUTED = (
    "control::controller::regional_routing::discovery::tests::"
    "learns_a_non_neighbor_through_borders_and_fences_its_prior_boot"
)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("tlc", "model", "direct_owner", "routed_owner"):
        parser.add_argument(name, type=lambda path: Path(path).absolute())
    args = parser.parse_args()
    output = Path(os.environ["TEST_UNDECLARED_OUTPUTS_DIR"])

    check = tlc.Check("safety", MODEL, SAFETY, constants="CONSTANT AllowBelowFloor = FALSE")
    reach = [replace(check, name=name, invariants=(*SAFETY, name), violation=name) for name in REACH]
    mutant = replace(check, name="allow-below-floor", constants="CONSTANT AllowBelowFloor = TRUE",
                     violation="DurablyBacked")
    result = tlc.run(args.tlc, args.model, output, check)
    for control in (*reach, mutant):
        tlc.run(args.tlc, args.model, output, control)

    fixtures = (("direct", args.direct_owner, direct.HANDOFF), ("routed", args.routed_owner, ROUTED))
    for name, binary, test in fixtures:
        (output / f"{name}-fixture.log").write_text(direct.exact_test(binary, test))

    tlc.publish(output, "routed_discovery_model", check, result, assumptions=(
        "one configured routed slot and one direct ingress, two generations, four abstract time beats",
        "production drive uses Snapshot::at, bounded uncertainty and nondecreasing projected time; "
        "qualified-within-lifetime is abstracted at drive boundaries",
        "production observe checks scope, configured key, signature, ingress and generation/issue order; "
        "the broker publishes only after Store::discover accepts a synced or reused floor",
        "report availability is current scoped observation versus live direct links at report time; "
        "no active recipient, WAN/media admission, topology convergence, or liveness claim",
    ))


if __name__ == "__main__":
    main()
