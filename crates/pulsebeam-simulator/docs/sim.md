# Simulation contract

A plan passes when the intended recipients observe the right sources and
content, unrelated recipients stay isolated, and client state converges after
recovery. A packet count or a nonempty discovery result proves none of these.
Use the [testing guide](simulation.md) to choose observations and replay a
failure.

## Production-shaped default

Start with `LocalNodeSim::new()`. Change one dimension when that dimension is
the subject of the test. Identify the premise and show that the run reached it.

| Dimension | Default | When to change it |
| --- | --- | --- |
| Placement | Four workers with pinned sockets and production admission balancing | Use `with_workers` to compare placements, including a single worker. Observe actual installation, not the socket hash. |
| Transport | Batched UDP, IPv4 | `with_tcp_only` exercises ICE-TCP. `with_ipv6` exercises IPv6. Use Linux for simultaneous dual-stack advertisement. |
| Link | `LinkProfile::wifi()` with seeded impairment | `fiber()` isolates signaling or allocation from impairment. `cellular()` exercises a mobile path. |
| Capacity | No imposed bottleneck | Use `with_bandwidth` to establish a rate constraint. |
| Randomness | `DEFAULT_SIM_SEED` | Promote a concrete failing seed or retained plan, not a search for a passing schedule. |
| Internal faults | None | Force a named condition and check its consumption and recovery. |

The [network driver](../../pulsebeam-sim-net/README.md) advances hosts in
virtual time. Each host has an interface address and loopback. Keep sockets,
child tasks, cancellation and teardown on their original host. A stopped host
cannot pass an old flight to a new incarnation. Controlled native worlds run
in separate processes. A seeded scheduling difference is evidence to
investigate, not a reason to retry until green.

Production uses Linux `recvmmsg`, `sendmmsg`, GRO and GSO. Simulation exercises
the same borrowed-datagram and accepted-prefix contract, not kernel offload.
`pulsebeam-udp` owns receive storage and destination attribution. Runtime owns
reuseport steering. TCP uses the same RFC 4571 framing as production. Check
partial writes and FIN after backpressure in addition to successful connection.

## Signaling contract under test

[Resource control](../../pulsebeam-proto/README.md) carries one bounded
canonical Protobuf message per authenticated RTP payload. Lite uses protected
UDP. WebRTC uses a separate negotiated unordered channel with zero
retransmissions. WHIP and WHEP keep their HTTP and SDP lifecycle.

- A declaration names one resource. Repeating the same request cannot install
  a second owner. Omission does not retire a resource. A stale result cannot
  settle a newer revision or revive an old generation.
- Correlate admission, local application and the exact accepted binding. A
  rejected replacement must preserve the incumbent. A successful write does
  not prove remote delivery or authority.
- Discovery and subscription are separately authorized. Only a complete,
  current query cut can prove absence. Known receivers can recover without
  waiting for a catalog walk. A replacement publication requires a fresh
  physical receiver, even under the same label.
- A Data label is literal. Exercise opaque packets independently of the
  optional message stage. Compare decoded application output under equivalent
  grants, packet facts, placement and impairment, not just packet counts.

## State invariants

1. A connection has one live owner. Late events cannot detach a replacement.
2. Every publication has one origin and one actor. A late subscriber cannot
   receive historical fanout. Source and recipient identity include room scope.
3. Repetition, reordering and withdrawal cannot duplicate a subscription. A
   pending subscription may wait for its source. Withdrawal ends that demand.
4. Moving an endpoint or publication transfers the same inbox, deadlines and
   outstanding work. Placement is not authority. A socket stays pinned.
5. Check exact authorized participant and publication sets after settling.
   A withdrawn source cannot remain visible or supply fresh delivery evidence.
6. Repaired or held packets retain their original source and grant. A fresh
   parent cannot authorize old work. An unrelated viewer must still progress.

Keep structural invariants at the production transitions that enforce them.
Private service state, counters and wire acknowledgements can establish a
premise but cannot replace a client observation.

## Required harness assertions

`ApplicationStateOracle` derives intent from plan operations. Bind active
admission IDs through public HTTP and client facts. Compare the SDK catalog,
receiver bindings and recipient output with that model, not with the server's
own selection. `assert_room_state_consistent` checks safety, not convergence.

At settled and post-recovery checkpoints:

- Check every intended recipient and every intentional bystander. Compare
  audio and video assignments independently by origin and kind.
- Reject duplicate membership, bindings or delivery. Retired producers and
  receivers cannot supply evidence for a replacement.
- Require decoded frames, recovered samples or exact messages as appropriate.
  Source-age claims cover the complete interval. Test loss and discontinuity
  according to the chosen delivery policy.
- Check progress of established unrelated media while control catches up.
  Distinguish legal pending intent from a failure to converge.

## Internal fault coverage

The [connectivity plans](../src/tests/connectivity.rs) use `BeginControllerStall`,
`ReconnectThroughWrongSocket` and `ExhaustEndpointWorker`. The last reserves
all remaining service slots on the selected worker during a real launch. The
[calibration case](../src/tests/calibration.rs) checks one refusal, HTTP 503,
continued delivery to an incumbent and successful SDK retry after release.

For each forced fault, prove the exact site and count, atomicity, eventual
convergence and fresh delivery. These witnesses do not explore every allocation,
mailbox or possible schedule. Network impairment and explicit lifecycle
operations have separate witnesses. A dropped topology change needs recovery;
a lossy lane needs an explicit loss or supersession contract.

## Review gate

Run the relevant owner from the [simulator package](../README.md). Require
fixed inputs, positive output, negative isolation, placement coverage and
convergence before and after the fault. For a regression, reproduce the
failure before changing production behavior. Follow the [contributor testing
contract](../../../docs/build.md#testing-contract).
