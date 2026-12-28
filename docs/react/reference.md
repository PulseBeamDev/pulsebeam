---
title: React API reference
description: Public API reference for the PulseBeam React SDK.
---

# API reference

`@pulsebeam/react` owns Agent, capture, publication, receive, playback, and data
lifetimes through React. Non-React browser applications use `@pulsebeam/web`.

## `useAgent`

```ts
useAgent(config: AgentConfig): Agent
```

The hook returns the actual Web SDK Agent on the first render. Reading state
and looking up logical handles during render do not start work. Call
`join(room)` and `leave()` from an event handler or a committed effect, not from
render. The hook observes state, applies token and log level changes after
commit, and closes its Agent when ownership ends. Do not also call `renew()`
for the same token prop.

```ts
interface AgentConfig {
  endpoint: string;
  token: string;
  logLevel?: LogLevel;
}
```

Key the owner to replace its Agent for a different endpoint or participant
session. Changing just the room or renewing the same participant's token does
not require a new key. Endpoint changes on an existing mount throw.

Load the SDK through a browser-only boundary. In SSR frameworks, disable server
rendering for the component that imports and uses the SDK. Keep owners above a
React `Activity` boundary if their resources must survive hiding: hiding
cleans up effects, including terminal Agent cleanup. Use a fresh keyed owner
when starting a new session.

## TypeScript enum values

Flat enums such as `AgentStatus` and `ErrorCode` are numeric. Compare values
with SDK members such as `AgentStatus.Joined` and `ErrorCode.NotReady`. Map
the result to a label for your UI, as shown in the
[React quickstart](./quickstart.md).

## `usePublish` and `useSubscribe`

```ts
const publication = usePublish(agent.video("camera"), capture.video);
const subscription = useSubscribe(
  agent.room("robots").participant("robot-42").video("front"),
);
```

Both hooks accept null targets, which acquire nothing and release any prior
owner. With a target they return null until creation after commit, then the SDK's
typed owner. The hooks observe `state()` internally; no separate snapshot hook
is needed. Operational failures remain state values. Invalid declarations and
unexpected creation or observation failures can reach the nearest Error Boundary.

`usePublish(track, source?, options?)` accepts local video, audio, or data refs.
Media sources may be matching SDK or capture sources; null or omitted source
retains a publication without input. Media options are `{ enabled: boolean }`,
with active defaults when omitted. Source changes replace only the pipe, and changing enabled state configures
the existing publication. Changing codec or data delivery replaces the owner.
Borrowed sources survive cleanup.
Data publication takes no source and returns `DataPublication`.

`useSubscribe(remoteTrack, options?)` accepts exact room-pinned video, audio,
or data refs, and room-pinned collection or data-set refs. Committed option
changes configure the same exact media subscription. Changing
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

Data publications default to `DataDelivery.Reliable`. Pass
`{ delivery: DataDelivery.Unreliable }` or `{ delivery: DataDelivery.Latest }`
to `usePublish` to choose another mode. Data subscriptions follow the selected
sources' delivery mode.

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
  readonly status: "idle" | "requesting" | "active";
  readonly error: ErrorInfo | null;
  request(): Promise<void>;
  stop(): void;
}
```

Call `request()` from a user gesture. It reads the latest committed options
and resolves after the acquired sources commit locally, not after join,
publication or playback. Changing options alone does not request media.
For device capture, a request with both camera and microphone off resolves
when the idle state commits, without asking for permission.
An existing capture remains usable during a replacement request and after a
failed replacement. Its status can be `"active"` while its error is visible.

`stop()` and unmount release the hook's tracks and cancel pending work. A new
request supersedes a pending request. Both cases reject the retired promise
without setting a new visible error. Expected acquisition failure rejects with
`AgentError.Operation` and exposes its `ErrorInfo` on the capture. Handle the
promise at the gesture as in the [quickstart](/react/quickstart).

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

<Video source={video} mirror={false} />
<Audio source={audio} />
```

`source` accepts matching captured media, a Web SDK media source, an already-owned
video or audio subscription, an admitted track handle from a collection, or
null. A logical remote selector is not a playback source: call `useSubscribe`
first. Null renders nothing.

Playback never creates or closes reception. Each view of a subscription acquires
its own playback output and releases it on unmount or source replacement.
Pending acquisition is cancelled; late output cannot attach to a retired view.
A supplied capture source is borrowed, not closed. Independent views do not
create extra subscription owners.

Both components forward normal media element props except `src` and `children`.
`autoPlay` defaults to true; Video also defaults `muted` and `playsInline` to true.
`mirror` composes with Video's provided style. Presentation changes do not recreate
the subscription. Configure reception through `useSubscribe`, not renderer props.

`onPlaybackError` receives a `PlaybackError` with a display-safe `ErrorInfo` and
`retry(): Promise<void>`. Call retry from a user gesture and await it. Its promise
fulfills when the current element actually starts playing, not when a request
is queued. A retired or superseded attempt rejects; it cannot succeed on behalf
of a replacement. Unexpected resource setup failures can reach an Error Boundary.
See [playback retry](/react/guides#remote-audio-and-autoplay).

## Discover one bounded page with `useWatch`

```tsx
const room = agent.room(roomName);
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
| `WatchStatus.Live` | `state.page` holds one complete immutable page. An empty participant array is valid. |
| `WatchStatus.Failed` | Inspect `state.error`; correct the cause and create a new watch. |
| `WatchStatus.Closed` | Final healthy close state; its page is cleared. A prior failure remains a failure on close. |
| `WatchStatus.Partial`, `WatchStatus.Stale` | Results are incomplete or not current. A missing row does not prove absence. |
| `WatchStatus.ResetRequired` | The continuation is no longer valid. Start again without a cursor. |
| `page.revision()` | Identifies the catalog view, not the revision of the watch observer. |
| `page.participants()` | Ordered publisher rows with an application `id` and a nonempty `publications` array. This is not a membership list. |
| `publication.trackId`, `publication.id` | Application track name and exact admitted publication ID, respectively. Use `trackId` for logical lookup. |
| `publication.kind.tag` | `Video`, `Audio`, or `Data`; message tracks expose `kind.inner.topicDelivery` on the Data variant. |
| `page.hasMore()`, `page.nextCursor()` | Explicit continuation. Replace the watch to request the next page; do not append every page automatically. |
| `page.cursorExpiresAtUnixSeconds()` | `0n` means the cursor expires with the view, not at a wall-clock deadline. |

The default limit is 100 participants, with a maximum of 500. An Agent owns at
most eight pending/live watches. Each watch retains one current page and allows
32 independent update cursors, with one pending `next()` per cursor. The SDK's
opaque continuation is bound to the room, view and session, not the page limit;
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
current Watch page, passing the participant's `id` and the publication's `trackId`.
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
An exact Reliable subscription reports unrecoverable continuity loss through `onError`.
PulseBeam does not apply JSON or text codecs. Applications must
encode, decode, validate, version, and decide how to handle malformed payloads.
Catch malformed-payload errors inside `onEvent` if reception should continue.

Payloads may be empty or arbitrary binary bytes, up to 65,536 bytes. Admission
copies bytes so later caller mutation does not alter the accepted send.
In every delivery mode, fulfillment means local admission. A later transport
failure does not change the result. Pending sends can reject on disconnect,
replacement, terminal failure, timeout, or a full queue. Handle each send's
promise even when rendering `state().sendError`.

Each receive owner buffers at most 256 events. Latest coalesces by publisher
track and Unreliable may drop queued events. Reliable overflow ends an exact
subscription. A data set reports a publication's continuity loss through
`DataEvent.SourceFailed` in `onEvent`; other sources can continue.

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

## Operation outcomes

| Operation | What return or fulfillment means |
| --- | --- |
| `join(room)`, `leave()`, `renew(token)` | Synchronous acceptance of intent, not admission, disconnection or credential confirmation. With `useAgent`, change the token prop to renew. |
| Declare with `publish`, `subscribe`, `watch`; Web `configure`; `pipeTo` | Synchronous acceptance, not a live binding. React runs declarations and reconfiguration after commit. Native media `configure` is asynchronous. |
| `await capture.request()` | Local acquisition has committed; no network or playback guarantee. |
| `await retry()` from a playback callback | The current attempt actually played on that element. |
| `await publication.send(bytes)` | Local admission, not transmission or remote application receipt. |
| Await readiness, output or observation acquisition, or owner `close()` | Completion of that operation. Web `playbackOutput()` and Native `observe()` acquire a physical incarnation; neither proves presentation. Update cursors close synchronously. |

Treat missing remote media, no local input, or no complete roster page as normal
pending states. During transient recovery, keep the owner and show its error
until the matching recovery succeeds; starting a retry need not clear it.
Cancellation and supersession end individual requests, not their successors.
Invalid inputs and contract violations are programming errors. Correct a
terminal admission denial and explicitly rejoin; replace an Agent that is
closed, replaced, or failed to start. Replace terminal resource owners when
appropriate, rather than rejoining for a local playback failure.

Read errors from the owner that can act on them:

| Owner | Current diagnostic |
| --- | --- |
| Agent | `state().error` for session and credential outcomes. Compare `desiredRoom` and admitted `room`; desired/evaluated join and credential revisions distinguish pending intent from a result. |
| Publication | `configuration.error`, `admission.error`, `admission.executionError` and `inputError` are separate. A pipe tracks attachment status; input installation failure belongs to the destination publication. |
| Subscription | Admission `error` and `executionError` are distinct from normal absence. Data `terminalError` ends only that receive owner. |
| Data publication | `sendError` is the current eligible send diagnostic, not a history or a substitute for awaiting the individual send. |
| Catalog, capture, element | Read the catalog or capture `error`, or handle that element's `onPlaybackError`. One lane does not replace another. |

Snapshots are immutable and revisioned. The same revision can return the same
object; updates are current-first and may coalesce. React hooks close observation
cursors on cleanup. If you open `updates()` yourself, use one pending read per
cursor and call `cursor.close()` when done; closing it does not close its owner.

Show the SDK's bounded `ErrorInfo.message` and use `ErrorInfo.code` for
programmatic handling. Do not display raw unexpected exceptions or log
credentials. An `AgentError.Operation` exposes its structured info as
`error.inner.info`.

## Capacity

Catalog watches, publications and subscriptions have independent resource limits.
Inspect state for admission or execution errors. Invalid declarations, including
duplicate ownership and local owner/cursor limits, can throw before returning an
owner. Close unused owners and cursors rather than adding speculative demand.
