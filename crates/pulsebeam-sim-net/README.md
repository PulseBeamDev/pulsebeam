# `pulsebeam-sim-net`

Simulation hosts share one in-memory network on the driving thread. Register
each interface before entering the network. Select its host before creating,
polling or dropping sockets. Names resolve only to registered interfaces.

Run `./bazel test //crates/pulsebeam-sim-net:unit_tests` to exercise TCP and
UDP through the Tokio socket shims. Production targets use OS sockets.
