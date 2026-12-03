# PulseBeam Meet

A browser meeting client built with the local `@pulsebeam/react` SDK. Use it to
publish camera/microphone media, view remote participants, and exchange chat and
reactions through data tracks.

## Join a local room

Use a Linux x86_64 checkout with the [host prerequisites](../../docs/build.md#host-prerequisites)
installed. Run commands from the repository root; Bazel builds the Web and React
packages automatically. Initial downloads require network access.

1. Start a local development server in its own terminal:

   ```bash
   ./bazel run --config=dev //:server -- --dev
   ```

   Development mode uses fixed, public credentials. Keep it local and protect
   its listeners with your host firewall; do not expose it to the internet.

2. Start Meet in a second terminal:

   ```bash
   ./bazel run //:meet_dev -- --port 3000
   ```

   When Next.js reports that it is ready, open <http://localhost:3000>. This
   localhost origin allows browser capture without a separate HTTPS setup.

3. Mint a development token in a third terminal:

   ```bash
   ./bazel run //:cli -- token --room demo --participant alice
   ```

4. Select **Enable camera and microphone** and allow access. The lobby requires both capture tracks
   before **Join room** becomes enabled, even if you only intend to view media.
   Confirm the camera preview appears, paste the token into **Bearer token**,
   set **Server URL** to `http://localhost:7070`, enter `demo` in **Room**, and
   select **Join room**. The token grants access; it does not select the room.

The room should show `alice`, `Room demo`, and a `connected` status. To see remote
video, mint another token with `--participant bob` in the same room and join from
a second tab. Mute both microphones to avoid feedback. Select the remote video
tile to spotlight it, or open **Chat** to exchange messages. The complete
[local two-participant demo](../../README.md#local-development-demo) also describes server ports.

If capture fails, enable camera and microphone permissions and select **Retry capture**.
To switch devices, select the camera or microphone, then select **Apply devices**.
If admission fails, check the server URL, confirm the server uses `--dev`, and
mint a fresh token. Development tokens expire after one hour.

Select **Leave** to disconnect and stop captured media. Then close the tabs and
stop Meet and the server with Ctrl+C. Returning to the lobby does not reopen
capture until you enable devices again.

## Build and check

```bash
./bazel test //apps/meet:check
./bazel test //apps/meet:component_tests
./bazel build //:meet
./bazel run //apps/meet:preview -- --listen 3000
```

The static export uses `https://demo.pulsebeam.dev`, not the local server.
Development mode defaults to `http://localhost:7070` when
`NEXT_PUBLIC_PULSEBEAM_SERVER_URL` is unset. The lobby's **Server URL** field lets
you choose another endpoint. For the local quickstart, use the development server
rather than the static preview.

`check` covers types, formatting, dependency boundaries, and exported entry/CNAME
integrity. Component tests mount the production app and React hooks in Happy
DOM with controlled external capture, runtime and playback outcomes. They cover
capture-gated join, admitted identities, actual chat/reaction rendering and sends,
playback retry wiring and Leave cleanup. Credential observation starts before form
entry and catches transient storage, URL, cookie and console effects in these
flows, not every possible future path.

These tests also run in root `//:fast` without exporting Meet or provisioning a
browser. Real transport, fresh decoded media and restrictive-autoplay premises
belong to the required Web-platform owner; component models do not certify those
boundaries or public hosting. See the [client QA boundaries](../../docs/build.md#client-qa-boundaries).

## Bounded room roster

Meet owns one live catalog page for the room, with explicit Next page and First
page controls. Loading and failure are distinct from an empty page. Presence-only
participants remain visible. An expired continuation is an error with a First
page recovery, not an automatic scan or silent reset.

The token needs Discover for roster metadata and Subscribe for media and data.
Meet owns media collections and chat and reaction readers for the joined room,
independent of the displayed roster page. Paging does not restart these readers
or detach playback. The SDK admits a bounded set of tracks; a roster page is
not a measure of receive capacity.

## Media and data tracks

Application identities come from admission. Meet renders admitted remote media
by publication ID. It previews the local camera directly and does not play its
own received audio or video. Reconnect retains room interest and local
publications; replacement receivers can restore playback for the same publication.

Camera and microphone controls enable or disable media handles rather than
detaching sources. Ordinary room interactions retry audio playback if the browser
has blocked it. Meet has no separate audio-unlock control.

Meet accepts reliable chat and unreliable reactions, and ignores its own data
loopback because it renders successful sends locally. If a chat source loses
continuity, Meet shows an interruption without stopping other chat sources.
Reactions are transient and may be lost or reordered.

Meet encodes text as UTF-8 JSON strings and validates decoded values at the
application boundary. Malformed UTF-8, invalid JSON, and non-string values are
ignored without ending the SDK stream. The SDK transports binary payloads and
provides no application codec.

Sender identity comes from the server-authored event `participantId`, not JSON.
The SDK suppresses duplicate `(trackId, sequence)` events; payloads carry only
chat or reaction content. Local chat rows are UI-owned and appear after local
acceptance because publications do not loop back. Successful send does not mean
remote delivery.
Reconnect restores data interest but creates fresh data tracks and sequence
spaces, without cross-publication recovery. Use matching server and SDK versions;
this contract has no legacy-mode or mixed-wire compatibility path.

## Native reconnect acceptance

The native-agent libwebrtc lifecycle case is required again in ordinary
simulation and replay after replacement media/topics/reconnect/close proof.
The [former native-str0m DTLS exclusion](../../crates/pulsebeam-simulator/docs/native-dtls-exception.md)
is historical, not a claim that the server's DTLS dependency was patched.
Shared browser media/topic recovery and production transport acceptance remain
separate requirements.
