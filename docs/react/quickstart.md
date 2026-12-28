---
title: React quickstart
description: Add live video and audio to your React app.
---

# Add video and audio to React

You own **your application's backend** and **React frontend**. PulseBeam
provides the separate media server, which you run.

```mermaid
flowchart TD
    subgraph app["Your application"]
        backend["Backend: signs tokens"] -->|"participant token"| frontend["React frontend in browser"]
    end
    frontend <-->|"connection + media"| server["PulseBeam media server"]
```

Works with Next.js, Vite, Astro + React, or your existing React app.

::: warning Matching builds required
These examples describe the current source API. Compatibility with released
SDK packages and server images has not been qualified for this revision. Obtain
matching Web/React SDK archives and a server image from a trusted build before
following the example. Do not assume registry latest or an older image supports
owned publications, subscriptions and room watches.
:::

## 1. Run the PulseBeam media server

With Docker (or Podman), set `PULSEBEAM_SERVER_IMAGE` to your matching server
image. Use a current IANA `leap-seconds.list` from the host time zone data
package. Adjust the mount source if your package installs it elsewhere.

```sh
docker run --rm --network host \
  --mount type=bind,src=/usr/share/zoneinfo/leap-seconds.list,dst=/app/leap-seconds.list,readonly \
  "$PULSEBEAM_SERVER_IMAGE" --dev --utc-policy /app/leap-seconds.list
```

The PulseBeam endpoint is `http://localhost:7070`.

::: warning Local development only
`--dev` trusts a fixed test key whose signing secret is publicly known.
Anyone can mint valid tokens for it. Never expose a `--dev` server publicly.
:::

## 2. Your app backend: issue a participant token

In **your application's backend** (Node.js), install the server SDK:

```sh
npm install @pulsebeam/server
```

`INSECURE_DEV_API_KEY` is a publicly known development-only API key matching
the server's `--dev` identity. In production, generate your own opaque API key,
store it according to your backend's secret-management policy, and pass it
explicitly to the server SDK. Never interpret or expose the key itself.

```ts
import { signParticipantToken, INSECURE_DEV_API_KEY } from "@pulsebeam/server";

function issueToken(participant: string) {
  return signParticipantToken({
    apiKey: INSECURE_DEV_API_KEY,
    grants: [{ rooms: ["demo"], allow: ["publish", "subscribe"] }],
    participant,
    expiration: Math.floor(Date.now() / 1000) + 3600,
  });
}
```

Call `issueToken(participantId)` for each stable application participant ID. Send
only the returned `token` to your React frontend through your application's API or
server-rendered props. Your backend can retain the returned `jti` for incident
correlation without logging the JWT.
Never send signing credentials to the browser. **In production:** run PulseBeam
without `--dev`, generate credentials with `./bazel run //:cli -- key`. The
command prints a private API key and public key-registry JSON. Store the API key
according to your backend's secret-management policy, pass it explicitly to the
server SDK, and place the public JSON at `key-registry.json` in the PulseBeam
server's working directory. Authenticate
users and authorize room access before issuing tokens.

For Rust, Go, or Python backends, use the corresponding server SDK.

## 3. Your React frontend: capture and join

Install the matching Web and React SDK archives in your application:

```sh
npm install /path/to/web-package.tgz /path/to/react-package.tgz
```

Render `Room` with `room="demo"` and a `config` containing the endpoint
(`http://localhost:7070`) and your backend's participant `token`. Run the
component in the browser; frameworks
that render on the server must load the SDK through a
[browser-only boundary](/react/reference#useagent).

<<< ./Room.tsx

Join connects the Agent and selects a default room. It does not open the camera
or grant access to tracks. Leaving stops sending and receiving but keeps the local preview
running. Unmount the component to release both the Agent and capture.

## 4. Try it

Open your app in two tabs with different participant tokens for the same
`demo` room. In both tabs, click **Join room** and **Enable camera and microphone**.
Enter the other tab's application participant ID (the one your backend used to
sign its token), then click **Show participant**. Both tabs should show
**Connection: connected** and **Capture: active**, and each tab should show the
other's video and play their audio. Use headphones to avoid feedback. If your
browser blocks audio, add a [playback retry button](/react/guides#remote-audio-and-autoplay).

## Add a roster when you need discovery

This example receives from an application-known participant ID; that requires
Subscribe, not Discover. To let users choose from room metadata, grant Discover
separately and use [one bounded `useWatch` page with explicit navigation](/react/guides#remote-discovery-and-video-receive-policy).
A watch lists authorized publications grouped by participant. It never starts reception and can close
without closing independent subscriptions. Do not replace known-address receive
paths with a global participant listing or an automatic all-page scan.

## Complete example

Explore the [complete React example](https://github.com/PulseBeamDev/pulsebeam/tree/main/apps/meet)
or see [capacity and configuration](/react/reference#capacity).

Next: [screen sharing and controls](/react/guides) ·
[API reference](/react/reference) · [Troubleshooting](/react/troubleshooting).
