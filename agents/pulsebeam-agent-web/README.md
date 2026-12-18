# PulseBeam Web

Install a trusted browser SDK archive matching your server:
`npm install /path/to/web-package.tgz`. This example targets the source API,
not an independently qualified pair of releases.

## Create and connect

Issue a short-lived participant token on your application backend. Keep signing
keys and API keys out of browser code.

```ts
import { Agent } from "@pulsebeam/web";

const agent = new Agent({
  endpoint: "https://media.example.com",
  token: "SHORT_LIVED_PARTICIPANT_TOKEN",
});
agent.join("conference-42");
```

Construction validates configuration and returns the Agent synchronously.
`agent.state()` is available immediately. No worker or connection starts until
work is accepted; construction does not select a room or acquire media.
`join(room)` selects the room and records connection intent. Use a token with
Join permission for that room. The call does not acknowledge admission or
media readiness. Read `agent.state()` to check admission.
When finished, close observations, subscriptions and publications, await
`agent.close()` and stop any caller-owned capture tracks separately.

For React applications use [PulseBeam React](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/react/quickstart.md).
