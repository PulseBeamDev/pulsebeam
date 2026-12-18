# pulsebeam-auth

Identity and Ed25519 credential primitives bundled under `vendor/pulsebeam-auth`
in the Rust server SDK source archive. Keep the directory intact; the SDK's
Cargo manifest resolves it locally. No separate installation is required.

Use [pulsebeam-server](https://github.com/PulseBeamDev/pulsebeam/blob/main/server/rust/README.md)
to sign participant tokens. This dependency is not a standalone signing SDK.
