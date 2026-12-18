# pulsebeam-server

Sign participant tokens locally on your backend. Python 3.10+ with a virtual environment. Install the local wheel with
`python -m pip install /path/to/pulsebeam_server-0.1.0-py3-none-any.whl`.

After authenticating and authorizing the caller, pass an opaque server API key.
Expiration is absolute Unix time in seconds. Use a short future expiry.

```python
from pulsebeam_server import sign_participant_token

def issue_token(api_key: str, expires_at: int) -> str:
    issued = sign_participant_token(
        api_key,
        grants=[{"rooms": ["general"], "allow": ["join", "publish", "discover", "subscribe"]}],
        participant="Alice",
        expiration=expires_at,
    )
    return issued.token
```

Send only the token to the client, never the key. Do not log credentials.
`INSECURE_DEV_API_KEY` is public and only for isolated local development.

[Build prerequisites](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#host-prerequisites)
