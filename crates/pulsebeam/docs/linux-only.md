# PulseBeam server: Linux-only

The PulseBeam server currently targets Linux. Portable protocol, core, routing,
runtime, and simulator crates can build on other platforms, but the server crate
has an explicit compile-time Linux gate.

## Compile-time gate

The gate lives in `pulsebeam/src/lib.rs` before the server modules:

```rust
#[cfg(not(target_os = "linux"))]
compile_error!(
    "pulsebeam server currently requires Linux. Portable crates (protocol, core, \
     simulator) build elsewhere; the server binary does not."
);
```

Keeping the gate near the crate root makes unsupported server builds fail
immediately instead of partway through platform-specific code.

## UDP socket selection

Linux selects a member of the reuseport group. The receiving socket resolves
the transport binding and redirects a batch to its owner when necessary. No
privileged setup is required. A STUN username can identify a candidate binding;
only ICE authentication establishes the flow.

The simulator can pin an authenticated flow to a virtual socket. A missed or
stale hint must not change which endpoint can receive the packet.

## Media clock prerequisites

Provide an unexpired IANA `leap-seconds.list` at
`/usr/share/zoneinfo/leap-seconds.list`, or pass `--utc-policy /path/to/leap-seconds.list`.
Install the host time-zone data or mount the file in a minimal container. The
server requires an initial UTC label covered by the table. Replace the table
atomically before it expires; the node checks for a replacement once a minute.

Configure the host time service for unsmeared UTC and a correct Linux
`CLOCK_TAI` offset, then pass `--unsmeared-utc`. That option attests the time
service configuration; matching UTC and TAI reads alone do not rule out a
smear. Without this attestation or valid kernel discipline evidence, the media
clock reports unknown absolute uncertainty. Lost discipline or policy expiry
keeps the media clock advancing monotonically, and recovery slews rather than
stepping it. This clock does not set the system clock or change transport time.

## CPU scheduling

`CAP_SYS_NICE` is not required to run the server. Dataplane `SCHED_FIFO`
promotion is a best-effort optimization; startup continues if it is unavailable.
The optional ICE-TCP executor lowers its priority to `SCHED_IDLE`, which does not
require that capability.

## CI

Complete acceptance requires a Linux host with working IPv4 and IPv6 loopback,
a dual-stack UDP listener, `UDP_SEGMENT` and `UDP_GRO` support. IPv6 must be
enabled on `lo`; global/routed IPv6, hardware NIC offload and privileged
network setup are not required. If a required capability is unavailable, use
an appropriately configured host/kernel. The tests report unsupported capability
as a failure and never change sysctls or silently skip it.

Root `./bazel test //:check` includes
`//crates/pulsebeam-udp:transport_conformance` for actual packet/offload
contracts and `//crates/pulsebeam:transport_conformance` for concurrent
dual-family SDK/SFU witnesses over UDP and passive ICE-TCP. Each supplies
explicit loopback interfaces but retains real native OS sockets. The TCP witness
also exercises the low-priority executor startup. These do not certify stock
deployed interface discovery or global IPv6. Connection/family evidence, recipient
payloads and cleanup have bounded event-driven operation deadlines of 30, 30
and 10 seconds; these are infrastructure limits, not application SLAs.

`//:fast` retains fallback/component/simulation proof and the distinct stock
production-native media witness. `//:slow` covers browser and broader simulation
gates; `//:test` includes all three routes.
