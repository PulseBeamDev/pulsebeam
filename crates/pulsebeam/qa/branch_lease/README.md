# Branch lease model

`//crates/pulsebeam:branch_lease_model` checks one publication, two viewers, a
shared relay, and an alternate gateway for viewer 1. It distinguishes two reasons
to retain a route:

- **Steady-state sharing:** each staged child owns one reference to the same
  upstream receive at its gateway. Withdrawal or expiry drops only that child;
  the last release retires the upstream receive and its send grant.
- **Protected overlap:** viewer 1 retains its old, authorized relay leg while
  preparing the alternate. Cutover requires the new leg's send grant. Loss of
  the old hop or of demand is not protected overlap continuity.

Pressure blocks new receive stages and ACK acceptance, not existing grants. A
single hop crash clears its volatile leases and changes its generation. Issued
downstream ACKs may still be delivered after release or crash. Weak fairness is
per eligible receive stage and exact ACK acceptance at both levels. The
recovery claim is eventual **stable send eligibility** for each continuously
wanted, available, unpressured leg. Neither restart nor environmental recovery
is assumed to happen.

## Check the implementation projection

Run `./bazel test --config=local //crates/pulsebeam:branch_install_proof`.
The gate combines the permit kernel, two exact owner witnesses, and the
existing two-viewer replay. It does not run the finite model again.

Compare the projected guards and effects, not model step counts or raw IDs.
Production observations may aggregate several steps or delay their effects.

| Projection | Model guard and effect | Implementation observation points |
| --- | --- | --- |
| `StageReceive` / `StageUpstream` | Wanted, available, unpressured; stage the exact hop and generation without granting send. | [`media_ingress::receive`](../../src/control/controller/regional_routing/media_ingress.rs), [`Input::stage_routed`](../../src/control/controller/regional_routing/media_protection.rs), and [`stage_wan_live_receive`](../../src/control/link/wan.rs). |
| `AcceptAck` / `AcceptUpstreamAck` / `RefuseAck` | Match the staged hop and generation before granting send; wrong or delayed mismatches have no lease effect. | [`routed_wan_ack`](../../src/control/link/wan.rs), [`Leases::receive`](../../src/control/controller/regional_routing/media_branch.rs), and [`WanLiveRouteAck`](../../src/control/controller/peer_ownership/relay/fabric.rs). Observe exact association and receive identity, not just a readiness bit. |
| `ProjectSend` | Distinguish publisher and relay grants; a relay's downstream grant requires its authorized upstream. | [`OriginSends::step`](../../src/control/controller/regional_routing/media_branch.rs) and [WAN transit reconciliation](../../src/control/controller/peer_ownership/relay/wan_transit.rs), including install readiness and cutoff. |
| `Release` | Drop only the matching child; preserve a still-referenced upstream, or retire the last one. | [`Leases::receive` / `expire`](../../src/control/controller/regional_routing/media_branch.rs) and [ingress planning and retirement](../../src/control/controller/regional_routing/media_ingress.rs). |
| `BeginOverlap` / `FinishOverlap` | Keep the old grant during preparation; retire it only after qualifying the alternate. | [Protected leg preparation and `drainable_primary`](../../src/control/controller/regional_routing/media_protection.rs). Production can require observed media in addition to the control-plane grant. |

The transport witness withholds an ACK until the staged child commits, then
checks exact identity and idempotent retirement. The permit witness checks
that a previous receive or association cannot withdraw its replacement. The
replay reaches shared demand, reroute, first release with a surviving viewer,
and final release. Its media observations confirm those lifecycle checkpoints;
they are not a proof of general wire copy counts.

An incomplete host or publication install is not a send grant. Reconciliation may
stutter while a receipt is pending, or discard and fence the partial install
on refusal, expiry or identity change. Child references are the live members
of an ingress plan, not a separate mutable counter; a local subscriber can
also keep the ingress after the last child leaves. Renewal without an identity
or readiness change is a stutter. A missing route or discarded receipt does
not create progress. Eventual repair requires the model's stated availability,
pressure and fairness premises; the implementation checks cover reached
histories, not arbitrary Rust interleavings or signing correctness. Numeric
generations stand for abstract exact receive identities, not a particular
field of the wire ACK.
