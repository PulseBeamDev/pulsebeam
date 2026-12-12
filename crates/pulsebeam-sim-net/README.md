# `pulsebeam-sim-net`

Simulation hosts share one in-memory network on the driving thread. Register
each interface with `Driver::new`, then call `start` with one future per host.
Each `step` advances all hosts by the same virtual interval (1 ms by default)
and returns whether the foreground tasks finished. The driver selects the
host for its tasks, child sockets and teardown. Names resolve only to
registered interfaces.

Run `./bazel test //crates/pulsebeam-sim-net:unit_tests` to exercise TCP and
UDP through the Tokio socket shims. Production targets use OS sockets.
