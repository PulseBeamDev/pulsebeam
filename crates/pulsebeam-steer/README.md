# `pulsebeam-steer`

Use `classify_bootstrap` to identify a candidate socket binding from a STUN
USERNAME. UDP and ICE-TCP check the same cluster, node and socket group.
A candidate does not establish a live binding or authenticate a flow.

`steer_flow` looks up existing UDP affinity. Missing or out-of-range mappings
pass to userspace. Classification never creates a flow. Callers own socket
lifetimes, binding validation, ICE authentication, admission and eviction.

## Wire format

The v0 ICE username fragment encodes 20 big-endian bytes as 32 Crockford
base32 characters:

```text
version (8) | cluster (16) | node (16) | socket (16) | binding serial (64) | nonce (40)
```

Cluster IDs must fit in 12 bits. Use `IceUfrag::try_new` for untrusted
values. The serial identifies a reservation, not a participant or worker.
STUN extraction uses the token before the first `:` and stays within the
declared message length. `FlowKey` has a 40-byte C layout and native-endian
map encoding.

Run `./bazel test //crates/pulsebeam-steer:{unit_tests,format,clippy}` to
check the allocation-free `no_std` implementation.
