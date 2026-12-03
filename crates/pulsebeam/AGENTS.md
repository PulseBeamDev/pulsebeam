# Dataplane ownership

Read [the ownership contract](docs/shard-owned-dataplane.md) before changing execution, routing, fanout, or packet movement. Follow [the identity conventions](docs/naming.md) when introducing a capability, wire token, local handle, or transport address.

* Runtime owns worker execution, runnable addresses, and physical network submission. Placement does not confer authority. Never run the same state owner on two workers.
* Fabric owns retained media, branch cursors and handoff settlement. Use exact Fabric identities at this boundary, not participant handles or compiled routes. Protocol drivers own framing and delivery admission.
* The controller owns identity, authorization, replacement and signaling. Existing shard code still applies topology and adapts legacy routes. Do not add another route planner, subscriber cache, or packet store there.
* Install and withdraw bindings on resource and source lifecycle events. An output poll may service installed work; it must not install a missing subscription.
* Cross-owner work transfers owned values through bounded, non-blocking paths. Node-local handles never appear on the wire.
* Preserve locality. A relaxed atomic still contends if unrelated workers write the same cache line. Use coherent snapshots for state whose fields must agree; justify narrow lint exceptions with the access pattern.
