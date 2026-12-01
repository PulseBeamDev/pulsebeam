---
title: React API reference
description: Public API reference for the PulseBeam React SDK.
---

# API reference

`@pulsebeam/react` owns Agent, capture, publication, receive, playback, and data
lifetimes through React. Non-React browser applications use `@pulsebeam/web`.

## `useAgent`

```ts
useAgent(config: AgentConfig): Agent | null
```

The hook returns null until a committed effect creates the actual Web SDK Agent.
It never joins implicitly. React observes that handle, renews authorization when
`token` changes, and closes it on unmount. Key the owning component when endpoint,
or participant identity changes.

```ts
interface AgentConfig {
  endpoint: string;
  token: string;
  logLevel?: LogLevel;
}
```

The returned type is `Agent` from `@pulsebeam/web`, including `join(room)`,
`state()`, `updates()`, and typed local and room-pinned remote lookups. Rendering
reads the same cached-by-revision `state()` object as the internal observation
bridge. Hook-owned Agents close on unmount; token prop changes call `renew()`.
Do not add a competing imperative token-renewal owner.

## `usePublish` and `useSubscribe`

```ts
const publication = usePublish(agent.video("camera"), capture.video);
const subscription = useSubscribe(
  agent.room("robots").participant("robot-42").video("front"),
);
```

Call dependent hooks in a mounted child after the Agent exists. Both hooks also
accept null references and return null until effect-owned creation. Their results
are the SDK's actual typed publication/subscription handles, not wrapper objects.
They observe `state()` internally; no separate snapshot hook is needed. Ongoing
admission and execution failures remain state values. Creation or observation
failures reach the nearest Error Boundary after cleanup.

`usePublish(track, source?, options?)` accepts local video, audio, or data refs.
Media sources may be matching SDK or capture sources; null or omitted source
retains a publication without input. Media options are `{ enabled: boolean }`,
with active defaults when omitted. Source changes replace only the pipe; option
changes configure the existing publication. Borrowed sources survive cleanup.
Data publication takes no source and returns `DataPublication`.

`useSubscribe(remoteTrack, options?)` accepts exact room-pinned video, audio,
or data refs. Committed option changes configure the same subscription. Changing
which track is selected closes the old handle and returns null until its
replacement exists. Unmount and Strict Mode replay close owned resources and
cursors.

| Exact subscription | Options |
| --- | --- |
| Video | `VideoSubscriptionOptions`: optional `visible` (default `true`), `height`, `minHeight`, `minFps`, `priority` (default `0`), and `jitterBufferTarget`. A full `VideoObservation` still works. |
| Audio | `AudioSubscriptionOptions`: optional `jitterBufferTarget`. |
| Data | No options. Returns `DataSubscription` with its typed `next()` event API. |

For example, `useSubscribe(remoteVideo, { jitterBufferTarget: 100 })` requests
100 milliseconds on the underlying WebRTC receiver. Both audio and video accept
finite numbers from 0 through 4000, including fractional values. Omitting the
field clears that subscription's hint. Options replace the previous options,
so pass any video settings you want to keep. When exact subscriptions share a
receiver, the largest explicit target from a live subscription using it wins.
With no explicit target, the receiver uses the browser default. Unsupported
browsers can ignore this best-effort preference; it does not guarantee playout
latency. Collection subscriptions do not take this option.

## Logical track lookup

```ts
const Camera = agent.video("camera");
const Microphone = agent.audio("microphone");
const Chat = agent.data("chat");
```

Track IDs are application-defined names. Lookup returns a stable logical
handle but does not reserve capacity, publish, subscribe, or play media. Local
refs expose `trackId()` and `publish()`. Remote refs expose `selector()` and `subscribe()`.
Data publications send bytes.

Equivalent SDK-issued handles within an Agent identify the same logical target.
Agent scope, local versus participant selection, participant ID, kind, track ID,
and room distinguish targets. Re-rendering with an equivalent handle
preserves its owner. A different target releases the old owner and acquires a
new one after commit. Fabricated handles are unsupported.

This is a source-breaking replacement of the React `track` export,
`TrackSpec`/`VideoTrackSpec`/`AudioTrackSpec`/`DataTrackSpec` exports, `.track(spec)`
methods, and local media setters. There are no deprecated aliases. The
caller-owned Web SDK also uses typed lookups, synchronous factories, and explicit
resource lifetimes.

Track IDs are case-sensitive. Use 1 to 36 ASCII letters, digits, underscores,
or hyphens (`[A-Za-z0-9_-]{1,36}`).

Data delivery is selected at publication or subscription creation, not lookup.
Pass `{ delivery: DataDelivery.Unreliable }` or `{ delivery: DataDelivery.Latest }`
to opt out of `DataDelivery.Reliable`, the default. A subscription requires the
selected mode on the exact source. Changing the selected mode replaces the owner.

## `useCapture`

```ts
useCapture("device", options: DeviceCapture): CaptureResult
useCapture("display", options: DisplayCapture): CaptureResult
```

Device options accept `video` and `audio` booleans or settings objects. Video
settings are `device`, `width`, `height`, and `frameRate`. Audio settings are
`device`, `echoCancellation`, `noiseSuppression`, and `autoGainControl`.
Display options require video as `true` or video settings, plus an audio
boolean.

```ts
interface CaptureResult {
  readonly video: CapturedVideo | null;
  readonly audio: CapturedAudio | null;
  readonly state: "idle" | "requesting" | "active" | "error";
  readonly error: MediaCaptureError | null;
  request(): Promise<void>;
  stop(): void;
}
```

Call `request()` from a user gesture. `stop()` ends all browser tracks owned by
that capture. Changed device options reconcile active or acquiring capture;
changed display options apply on the next explicit request. Unmount releases
capture.

`MediaCaptureError` has a stable `code`, optional media `kind`, message, and
cause. Codes distinguish unavailable APIs, invalid constraints, permission,
device, cancellation, and browser failures.

## `useDevices`

```ts
useDevices(): DevicesResult
```

The result has readonly `cameras`, `microphones`, `state`, and `error`. Devices
are typed `{ kind, id, label }` objects suitable for `useCapture`. Device labels
may be empty before permission is granted.

## `Video` and `Audio`

```tsx
const video = useSubscribe(remoteVideo, {
  visible: true, height: 360, minHeight: 180, minFps: 15, priority: 100,
});
const audio = useSubscribe(remoteAudio);

<Video source={video} mirror={false} onPlaybackError={({ error, retry }) => {}} />
<Audio source={audio} onPlaybackError={(failure) => setFailure(failure)} />
```

`source` accepts matching captured media, a Web SDK media source, an already-owned
video or audio subscription, a `MediaObservation`, or null. A logical remote track
is not a playback source: call `useSubscribe` first. Null renders nothing.

Playback never creates or closes reception. Each view of a subscription acquires
its own observation clone and releases only that clone and its update cursor on
unmount or source replacement. Pending acquisition is cancelled; late output
cannot attach to a retired view. An explicitly supplied `MediaObservation` or
capture source is borrowed, not closed. Independent views do not create extra
subscription owners.

Both components forward normal media element props except `src` and `children`.
`autoPlay` defaults to true; Video also defaults `muted` and `playsInline` to true.
`mirror` composes with Video's provided style. Presentation changes do not recreate
the subscription. Configure reception through `useSubscribe`, not renderer props.

`onPlaybackError` receives a `PlaybackError` containing the original browser
`error` and `retry()`. Call retry from a user gesture when autoplay is blocked.
A retired view's retry does nothing; callback changes use the latest committed
callback. Resource setup failures reach the nearest React error boundary.

## Discover one bounded page with `useWatch`

```tsx
const room = useMemo(() => agent.room(roomName), [agent, roomName]);
const watch = useWatch(room, { limit: 100, cursor });
const state = watch?.state();
```

`useWatch(roomRef | null, config?)` returns the actual owned Web `Catalog`, or
`null` until committed ownership. It observes updates internally, so reading
`watch.state()` in render rerenders when the state changes. A null room acquires
nothing. Unmount closes this watch, not independently owned subscriptions.

Room, limit and cursor are immutable scope. Changing the room or config values
replaces the watch; recreating an equivalent config object does not. Cursor bytes
are copied and compared by value. Omit the cursor for the first page.

| Value | Contract |
| --- | --- |
| `WatchStatus.Loading` | No complete page yet; not a successful empty result. |
| `WatchStatus.Live` | `state.participants` is the participant list for one complete immutable page. An empty participant array is valid. |
| `WatchStatus.Failed` | Inspect `state.error`; correct the cause and create a new watch. |
| `WatchStatus.Closed` | Final healthy close state; its page is cleared. A prior failure remains a failure on close. |
| `state.participants` | Ordered participant metadata: application `id()` and `tracks()`. Presence-only participants have no publications. |
| `publication.trackId`, `publication.id` | Application track name and exact admitted publication ID, respectively. Use `trackId` for logical lookup. |
| `publication.kind.tag` | `Video`, `Audio`, or `Data`; data also carries `kind.inner.delivery`. |
| `state.hasMore`, `state.nextCursor` | Explicit continuation. Replace the watch to request the next page; do not append every page automatically. |
| `state.cursorExpiresAtUnixSeconds` | Continuation expiry. Invalid, expired or wrong-scope cursors fail explicitly; offer a first-page restart. |

The default limit is 100 participants, with a maximum of 500. An Agent owns at
most eight pending/live watches. Each watch retains one current page and allows
32 independent update cursors, with one pending `next()` per cursor. The server's
opaque continuation expires after 60 seconds and is bound to the room and limit;
it does not confer permission. Retained application snapshots remain stable when
a newer page replaces the current page.

Non-React callers use `agent.room(name).watch(config)`, `state()`, `updates()` and
`close()`. Update cursors are current-first and coalesced, not an event log.
Closing a cursor releases only that cursor; closing the watch releases its page
and reservation. Discovery requires Discover permission independently of Subscribe.

See [bounded roster navigation](/react/guides#remote-discovery-and-video-receive-policy).

## Look up pinned participants and tracks

```ts
agent.room(room).participant(id): RemoteParticipant
participant.video(trackId): RemoteVideoTrack
participant.audio(trackId): RemoteAudioTrack
participant.data(trackId): RemoteDataTrack
```

Lookup is inert. Use an application-known address or a publication from the
current Watch page, passing the participant's `id()` and the publication's `trackId`.
These logical handles survive temporary absence and replacement but stay pinned
to their literal room. They do not enumerate participants or publications:
`agent.participants`, `participant.tracks` and global snapshot catalog/mapping/media
fields are absent. Session snapshots are not a discovery API.

Create receive demand with `useSubscribe`. Known-address Subscribe does not
require Discover, and a watch never creates media reception. Skip your own
application participant ID when turning a roster into receive owners.

## `Data`

```tsx
<Data
  track={agent.room("meeting").participant("alice").data("chat")}
  onEvent={handleEvent}
  onError={report}
/>
```

Each committed mount owns one event subscription to its pinned participant.
Receiving does not require watching the room catalog. To send, retain an owned
publication created with `usePublish`:

```tsx
const publication = usePublish(agent.data("chat"));

async function send(payload: Uint8Array) {
  if (!publication) return;
  await publication.send(payload);
}
```

The hook returns null until its effect creates the publication, then closes it
on unmount. Handle send failures at the application action.

Use `DataEvent.Message.instanceOf(event)` to narrow to a message. Read the
message's `participantId`, `publicationId`, `sequence` and `data` from
`event.inner`. `DataEvent.Discontinuity.instanceOf(event)` narrows to a source
change with `previousPublicationId` and `publicationId`.

A discontinuity reports source replacement on a stream that can continue.
Reliable subscriptions report unrecoverable continuity loss through `onError`.
PulseBeam does not apply JSON or text codecs. Applications must
encode, decode, validate, version, and decide how to handle malformed payloads.
Catch malformed-payload errors inside `onEvent` if reception should continue.

Payloads may be empty or arbitrary binary bytes, up to 65,536 bytes. Admission
copies bytes so later caller mutation does not alter the accepted send.
Resolution means local transmission acceptance, not remote delivery. Pending
sends reject on disconnect, invalid binding, terminal failure, timeout, or host
rejection rather than migrating to replacement publications.

Each receive owner buffers at most 256 events. Latest coalesces by publisher
track, Unreliable may drop queued events, and Reliable overflow ends only the
affected subscription.

`onEvent` has type `(event: DataEvent) => void | Promise<void>`. Each mount
runs one serial loop and awaits the handler before taking its next event. Other
mounts, including mounts of the same track, continue independently. Awaiting is
not transport backpressure, persistence, exactly-once processing, or protection
against overload loss.

The next event uses the latest committed callback. Callback changes do not
resubscribe or replace a running handler. A handler throw/rejection or receive
failure stops that loop, releases its receive owner, and reports once to the
current `onError`, or the diagnostic fallback when absent. Reporting failures
cannot prevent cleanup. Callback changes do not restart a failed loop; remount
`Data` to restart it.

Unmount or target replacement promptly cancels receive ownership, even if an
application promise is still pending. No further handlers or late error
callbacks run for that retired lifetime. An already-running application promise
cannot be forcibly cancelled, and its side effects cannot be undone.

## Connection and errors

Read `agent.state().status` for the `AgentStatus` lifecycle and `state.error`
for an `ErrorInfo` with a stable `code` and a `message`. `join(room)` records the
intended room; `state.room` identifies the admitted room. Transient transport
loss does not release logical owners. Unmount and session replacement release
their owners. Closing an Agent is final. Present errors without logging credentials.

## Capacity

Catalog watches, publications and subscriptions have independent resource limits.
Inspect their state for admission or execution errors. Close unused owners rather
than creating speculative receive demand.
