# `pulsebeam-sim-net`

Simulation hosts share one in-memory network on the driving thread. Register
each interface with `Driver::new`, then call `start` with one future per host.
Each `step` advances all hosts by the same virtual interval (1 ms by default)
and returns whether the foreground tasks finished. The driver selects the
host for its tasks, child sockets and teardown. Names resolve only to
registered interfaces.

Use `serve` for a restartable background service. `crash` drops its tasks,
resets that host's sockets and discards flights to or from its old lifetime.
`bounce` starts the service again. Other hosts keep their clocks and sockets.

`set_path` changes one direction. `set_pair` changes both. Holding a path
keeps its packets within the same per-path limit; opening releases them
without sampling latency again. Partitioning discards queued traffic.
Endpoint capacity and shaping stay with the host adapter.

Run `./bazel test //crates/pulsebeam-sim-net:unit_tests` to exercise TCP and
UDP through the Tokio socket shims. Production targets use OS sockets.
