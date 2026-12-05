# Mesh exchange protocol model

Run `./bazel test --config=local //crates/pulsebeam:mesh_sync_model --nocache_test_results --test_output=errors` from the repository root. The target retains TLC logs and configurations for the main check, the recovered-lane witness, and the stale-refresh control.

Each router has its own view of the other router. A directional partition can block delivery and change what an origin claims on renewal without immediately changing the peer's view. The graph admits an edge only when the two live reports in that observer's view name each other's exact generations. Expiry removes a remote report from the graph but does not erase its enrollment stamp. Reboot resets the rebooting router's own view, not its neighbor's. One queue slot per active direction models backpressure and send deadlines; one item can outlive a lane replacement. The recovered-lane witness requires accepting a newer report on the fresh lane before refusing delayed work from that same, non-rebooting sender. The stale-refresh control permits an equal stamp to reactivate an expired view and must violate `MonotoneEnrollment`.

`ConditionalConvergence` checks what happens if the network enters a stable, timely renewal round with no more lane changes. Weak fairness of publication, enqueue and queue service in each direction must then deliver both final revisions and leave both views on the bilateral edge. The final round reserves one revision per origin and abstracts away expiration during timely service. It does not claim convergence during indefinite partitions, under fairness without a deadline margin, or for infinite revision arithmetic.

## Production refinement

Run `./bazel test --config=local //crates/pulsebeam:mesh_exchange_proof --nocache_test_results --test_output=errors`. `MeshExchangeRefinement.tla` imports `MeshSync` and enumerates a finite one-step domain of local lifecycle and adapter fixtures. The gate compares both directions of edge-set equality against shipped Rust exercised through its wire receive, publication, freshness and regional lane operations. It retains the TLC configuration and log, both sorted edge exports, and a receipt binding the models and executable owners.

The local view retains the known generation, revision, claim, source, role, and remaining lease even when its usable edge set becomes empty. Each row compares both directed adjacency edges, not installed routes. A fresh authenticated report can take `Accept`. Queue-only effects of `Refuse` are hidden in the local view, so rejection projects to stutter there, as does an ineligible envelope. Equality at the expiry boundary neither updates the lease nor reintroduces an edge. Relay rows assume a pinned router and a fixture origin; production cannot infer the current boot of an arbitrary forwarded origin from that router's lane. The adapter fixtures check enqueue, backpressure and retry, replacement cursor reset, and exclusion of an old mailbox after a fresh revision is admitted.

The comparison does not cover all production executions, packet authentication, transport deadlines or convergence. The separate model target checks its finite fairness claim, and `mesh_path_proof` owns weighted path computation.

## Production evidence map

| Model boundary | Existing production owner |
| --- | --- |
| Publication, enrollment, revision order and expiry | [`Exchange::reconcile`, `Exchange::accept` and `Record::report`](../../src/cluster/mesh/exchange.rs). The [exchange tests](../../src/cluster/mesh/exchange/tests.rs) exercise wire receipt, replay after expiry and re-advertising on a replacement lane under `//crates/pulsebeam:cluster_tests`. |
| Bilateral edge admission | [`Graph::cost`](../../src/cluster/mesh.rs) and [`search::bilateral_weight`](../../src/cluster/mesh/search.rs). The [mesh tests](../../src/cluster/mesh/tests.rs) exercise exact-generation adjacency under `//crates/pulsebeam:cluster_tests`; `//crates/pulsebeam:mesh_path_proof` owns the separate weighted search claim. |
| Bounded send and lane replacement | [`Exchange::flush` and `Outbound`](../../src/cluster/mesh/exchange.rs), [`reconnect_regional` and `drain_control`](../../src/control/controller/peer_ownership/provisioned.rs), and `//crates/pulsebeam:regional_lane_contract`. The refinement exercises queued work on a retired mailbox and a refused late completion using local stream fixtures. |
| Origin reboot generation | [`Identity`](../../src/cluster/identity.rs) and [`RegionTree`](../../../pulsebeam-fabric/src/regional/topology.rs) own durable generation and enrollment. The model advances one origin's generation without simulating storage or authentication. |

Neither owner claims actual queue capacities, transport timing, general multi-hop flooding, or installed-route hysteresis.
