# PulseBeam Rust server SDK

Sign participant tokens locally on your backend. Use Rust 1.92+. Unpack the source archive with its vendored dependency and add
`pulsebeam-server = { path = "/path/to/unpacked/sdk" }` under `[dependencies]`.

After authenticating and authorizing the caller, pass an opaque server API key.
Expiration is absolute Unix time in seconds. Use a short future expiry.

```rust
use pulsebeam_server::{Action, Grant, GrantSet, sign_participant_token};

fn token(api_key: &str, expires_at: u64) -> Result<String, Box<dyn std::error::Error>> {
    let grants = GrantSet::new(vec![Grant::new(
        vec!["general".into()],
        vec![Action::Join, Action::Publish, Action::Discover, Action::Subscribe],
        None, None, None,
    )?])?;
    let issued = sign_participant_token(api_key, &grants, "Alice", expires_at)?;
    Ok(issued.token)
}
```

Send only the token to the client, never the key. Do not log credentials.
`insecure_dev_api_key()` is public and only for isolated local development.

[Build prerequisites](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#host-prerequisites)
