<h1><img src="https://pulsebeam.dev/favicon.svg" alt="" width="36" align="absmiddle"> PulseBeam</h1>

**The open-source realtime stack for audio, video, and data.**  
**Built to stay out of your way.**

PulseBeam is a Rust media server for browser and native applications. Use the Web or React SDK in a browser. Rust applications can drive the [PulseBeam Native packet engine](https://github.com/PulseBeamDev/pulsebeam/blob/main/agents/pulsebeam-agent-native/examples/packet_client.rs) directly.

Participants publish named audio, video, and data tracks into a room. Each participant can both send and receive tracks. We'd rather improve a default than add another knob.

[Get started](#local-development-demo) · [Documentation](https://docs.pulsebeam.dev) · [Meet example](https://github.com/PulseBeamDev/pulsebeam/tree/main/apps/meet) · [Discord](https://discord.com/invite/Bhd3t9afuB)

## The model

- **Room:** A namespace for discovering participants and tracks. It does not own your application's lifecycle.
- **Participant:** An identity in a room. It can represent a person, agent, device, or service.
- **Track:** Named audio, video, or application data published by a participant.
- **Agent:** The bidirectional SDK handle for one participant: publish local tracks, discover and receive remote tracks, send and receive data, and observe connection state.

<img src="./assets/boundaries.svg" alt="Your backend issues participant tokens. Inside a room, two bidirectional Agents connect through PulseBeam. Each participant publishes local named tracks and receives remote named tracks." width="900">

Your backend owns authentication, authorization, application state, persistence, and APIs. PulseBeam owns the realtime path.

## Work with tracks

Start with the [React quickstart](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/react/quickstart.md) to install the SDK and issue short-lived participant tokens on your backend. Keep signing keys off the client.

To watch a known peer publishing `camera` and `microphone`, pass the server endpoint, a token granting Join and Subscribe, the room name and the other participant's ID:

```tsx
import { Audio, Video, useAgent, useSubscribe } from "@pulsebeam/react";

type Props = { endpoint: string; token: string; room: string; peer: string };

export function Viewer({ endpoint, token, room, peer }: Props) {
  const agent = useAgent({ endpoint, token });
  const remote = agent.room(room).participant(peer);
  const video = useSubscribe(remote.video("camera"), { priority: 200 });
  const audio = useSubscribe(remote.audio("microphone"));
  const state = agent.state();

  return (
    <>
      <button onClick={() => agent.join(room)}>Join room</button>
      {state.error && <p role="alert">{state.error.message}</p>}
      <Video source={video} style={{ width: 320, height: 240 }} />
      <Audio source={audio} />
    </>
  );
}
```

Joining requests admission. To send your own media, request devices from a user gesture with `useCapture` and publish each source with `usePublish`. See the [two-way room](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/react/Room.tsx).

### Video demand follows the UI

Use `useSubscribe` to request a track and set receive preferences such as priority. Unmounting just `Video` stops playback, not the subscription. Mount the subscription hook in the tile to release both when the tile disappears.

If you don't know the peer ID, [discover participants with a bounded roster](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/react/guides.md#remote-discovery-and-video-receive-policy). Discovery requires its own permission and doesn't start media reception.

### Data is a track, too

`agent.data("chat")` identifies a local track. Use `usePublish` to own the publication and await its `send` operation. Choose delivery on the owner, not the track lookup. Payloads are bytes, and even the default Reliable delivery is live, not durable storage.

[Data delivery and recovery](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/react/guides.md#data-tracks)

<a id="local-development-demo"></a>

## Local development demo

The source development setup currently targets Linux x86_64. Start from a checkout with the [host prerequisites](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#host-prerequisites).

Start the server:

```sh
./bazel run --config=dev //:server -- --dev
```

Start Meet:

```sh
./bazel run //:meet_dev -- --port 3000
```

Create two participant tokens:

```sh
./bazel run //:cli -- token \
  --room demo \
  --participant alice

./bazel run //:cli -- token \
  --room demo \
  --participant bob
```

Open `http://localhost:3000` in two tabs. Use Alice's token in one tab and Bob's in the other. In both tabs, set the server URL to `http://localhost:7070`, enter `demo` in **Room**, enable camera and microphone access, and join.

Each tab should discover the other participant. Select the remote video tile to view its camera. Mute both microphones to avoid feedback.

Development mode uses public credentials. Do not expose a `--dev` server to the internet. The local server uses TCP `7070` for signaling and TCP/UDP `3478` for WebRTC.

## How we test

Our [deterministic simulator](https://github.com/PulseBeamDev/pulsebeam/tree/main/crates/pulsebeam-simulator) runs the server and PulseBeam Native over a controlled network. We check which packets reach each receiver and how delivery recovers after failures. Separate interoperability tests use real libwebrtc peers to send and receive media and verify decoding.

Virtual time lets us run many repeatable network scenarios, sometimes faster than real time. It does not reproduce every browser or operating system behavior, so we also test in browsers and against real network sockets.

We also [check the checks](https://github.com/PulseBeamDev/pulsebeam/tree/main/crates/pulsebeam-simulator#calibrate-public-contract-detectors) by injecting faults and verifying that the test suite catches them. The [testing guide](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md#client-qa-boundaries) explains the current QA boundaries.

## Client transports

The Web SDK uses browser WebRTC and handles SDP, ICE candidates, transceivers, and renegotiation. PulseBeam Native uses protected RTP over UDP without libwebrtc. Your Rust application supplies the clock, network I/O and scheduling. It can forward packets without decoding them.

## Where things stand

PulseBeam is under active development.

| Component | Status |
| --- | --- |
| Server | Self-hostable |
| Web SDK | Available |
| React SDK | Available |
| PulseBeam Native | Rust packet engine available from source |
| Managed native SDKs | Not yet published |
| Audio | Opus |
| Video | H.264 Baseline |
| Transport | Browser WebRTC or Native RTP over UDP |

If something breaks or does not fit what you are building, [open an issue](https://github.com/PulseBeamDev/pulsebeam/issues) or [talk with us on Discord](https://discord.com/invite/Bhd3t9afuB).

<details>
<summary>Metrics and profiling</summary>

Prometheus metrics:

```text
http://localhost:6060/metrics
```

CPU profiles:

```text
http://localhost:6060/debug/pprof/profile?seconds=30
```

Keep port `6060` private.

</details>

[Build and development](https://github.com/PulseBeamDev/pulsebeam/blob/main/docs/build.md) · [Roadmap](https://github.com/orgs/PulseBeamDev/projects/2/views/4) · [Benchmark write-up](https://pulsebeam.dev/blog/moving-to-thread-per-core)

**License:** [Server and PulseBeam Native: AGPL-3.0](https://github.com/PulseBeamDev/pulsebeam/blob/main/LICENSE) · [Web SDK: Apache-2.0](https://github.com/PulseBeamDev/pulsebeam/blob/main/agents/pulsebeam-agent-web/LICENSE)
