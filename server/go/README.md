# PulseBeam Go server SDK

Sign participant tokens locally on your backend. Use Go 1.24+. Add this to your application's `go.mod`:

```go
require github.com/PulseBeamDev/pulsebeam/server/go v0.0.0
replace github.com/PulseBeamDev/pulsebeam/server/go => /absolute/path/to/pulsebeam/server/go
```

After authenticating and authorizing the caller, pass an opaque server API key.
Expiration is absolute Unix time in seconds. Use a short future expiry.

```go
import pulsebeam "github.com/PulseBeamDev/pulsebeam/server/go"

func issueToken(apiKey string, expiresAt uint64) (string, error) {
    issued, err := pulsebeam.SignParticipantToken(
        apiKey,
        []pulsebeam.Grant{{
            Rooms: []string{"general"},
            Allow: []pulsebeam.Action{pulsebeam.Join, pulsebeam.Publish, pulsebeam.Discover, pulsebeam.Subscribe},
        }},
        "Alice", expiresAt,
    )
    if err != nil {
        return "", err
    }
    return issued.Token, nil
}
```

Send only the token to the client, never the key. Do not log credentials.
`pulsebeam.InsecureDevAPIKey()` is public and only for isolated local development.

[Build prerequisites](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#host-prerequisites)
