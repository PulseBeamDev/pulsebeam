# @pulsebeam/server

Sign participant tokens locally on your backend. Use Node.js 22+ with ESM. Install the local archive with
`npm install /path/to/package.tgz`, not a public registry.

After authenticating and authorizing the caller, pass an opaque server API key.
Expiration is absolute Unix time in seconds. Use a short future expiry.

```ts
import { signParticipantToken } from "@pulsebeam/server";

function issueToken(apiKey: string) {
  return signParticipantToken({
    apiKey,
    grants: [{ rooms: ["general"], allow: ["join", "publish", "discover", "subscribe"] }],
    participant: "alice",
    expiration: Math.floor(Date.now() / 1000) + 3600,
  });
}
```

Send only the token to the client, never the key. Do not log credentials.
`INSECURE_DEV_API_KEY` is public and only for isolated local development.

[Build prerequisites](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#host-prerequisites)
